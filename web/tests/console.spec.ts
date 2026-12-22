import { expect, test, type Page } from '@playwright/test'

const owner = (page: Page) => page.getByText('由你控制', { exact: true })
const lock = (page: Page) => page.getByRole('button', { name: '锁定指针', exact: true })
const image = (page: Page) => page.getByAltText('目标机视频')

async function openConsole(page: Page) {
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  // A streaming MJPEG response need never reach its final load event.
  await expect(image(page)).toHaveJSProperty('naturalWidth', 1280)
  await expect(image(page)).toBeVisible()
  await expect(page.getByRole('button', { name: /取得控制权|归还控制权/ })).toHaveCount(0)
  await expect(page.locator('.workspace')).not.toContainText('只读')
}

// Headless browser contexts can both stay in the foreground.
async function setFocus(page: Page, focused: boolean) {
  await page.evaluate(focused => {
    document.hasFocus = () => focused
    window.dispatchEvent(new Event(focused ? 'focus' : 'blur'))
  }, focused)
}

async function expectInput(page: Page, active: boolean, keys: number, buttons: number) {
  await expect.poll(async () => {
    const response = await page.request.get('/api/v1/status')
    return response.json()
  }, { timeout: 2000 }).toMatchObject({
    lease: { active },
    hid: { keys_down: keys, buttons_down: buttons },
  })
}

test('前台会话自动接管，失焦释放键鼠并让等待中的会话接管', async ({ page, browser, baseURL }) => {
  const other = await browser.newPage({ baseURL })
  try {
    await openConsole(page)
    await expect(owner(page)).toBeVisible()
    await expect(lock(page)).toBeEnabled()
    let requests = 0
    other.on('request', request => {
      if (request.method() === 'POST' && request.url().endsWith('/api/v1/control/lease')) requests++
    })
    await openConsole(other)
    await expect(other.getByText('其他会话占用', { exact: true })).toBeVisible()
    await expect(lock(other)).not.toBeVisible()

    await page.locator('.video-frame').click()
    await page.keyboard.down('Shift')
    await page.keyboard.down('a')
    await page.mouse.down()
    await expectInput(other, true, 2, 1)

    expect(requests).toBe(0)
    await setFocus(page, false)
    await expect(owner(page)).not.toBeVisible()
    await expect(owner(other)).toBeVisible()
    await expectInput(other, true, 0, 0)
    expect(requests).toBe(1)
    await other.locator('.video-frame').click()
    await other.keyboard.down('b')
    await expectInput(page, true, 1, 0)
    await other.keyboard.up('b')
    await expectInput(page, true, 0, 0)
    await setFocus(other, false)
    await expectInput(page, false, 0, 0)
    await setFocus(page, true)
    await expect(owner(page)).toBeVisible()
    await expectInput(page, true, 0, 0)
  } finally {
    await other.close()
  }
})

test('退出会话终止已打开的视频流，重新进入后自动接管且无按键残留', async ({ page }) => {
  await openConsole(page)
  await expect(owner(page)).toBeVisible()
  await page.locator('.video-frame').click()
  await page.keyboard.down('a')
  await expectInput(page, true, 1, 0)

  // This reader survives React unmounting the image. The server must end the stream.
  const reader = await page.evaluateHandle(async () => {
    const response = await fetch('/video/stream.mjpeg', { cache: 'no-store' })
    const reader = response.body!.getReader()
    if (!response.ok || (await reader.read()).done) throw new Error('MJPEG stream unavailable')
    return reader
  })
  await page.getByRole('button', { name: '退出会话' }).click()
  const enter = page.getByRole('button', { name: '进入模拟器' })
  await expect(enter).toBeVisible()
  await expect(image(page)).toHaveCount(0)
  expect((await page.request.get('/api/v1/status')).status()).toBe(401)
  await reader.evaluate(async stream => {
    while (!(await stream.read()).done) {
      // Drain frames buffered before logout.
    }
  })

  await enter.click()
  await expect(image(page)).toHaveJSProperty('naturalWidth', 1280)
  await expect(owner(page)).toBeVisible()
  await expectInput(page, true, 0, 0)
})

test('采集代理离线时隐藏旧画面，恢复后重新连接', async ({ page }) => {
  let offline = false
  await page.route('**/api/v1/status', async route => {
    const response = await route.fetch()
    const status = await response.json()
    status.mode = 'hardware'
    status.video.state = offline ? 'offline' : 'available'
    status.video.source = 'capture-agent'
    await route.fulfill({ json: status })
  })
  await openConsole(page)
  await expect(page.getByText('设备代理', { exact: true })).toBeVisible()
  await expect(owner(page)).toBeVisible()
  await page.locator('.video-frame').click()
  await page.keyboard.down('a')
  await expectInput(page, true, 1, 0)
  offline = true
  await expect(image(page)).toBeHidden()
  await expect(image(page)).not.toHaveAttribute('src')
  await expect(owner(page)).not.toBeVisible()
  await expectInput(page, false, 0, 0)
  offline = false
  await expect(image(page)).toBeVisible()
  await expect(owner(page)).toBeVisible()
  await expectInput(page, true, 0, 0)
})
