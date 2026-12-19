import { expect, test, type Page } from '@playwright/test'

const claim = (page: Page) => page.getByRole('button', { name: '取得控制权' })
const release = (page: Page) => page.getByRole('button', { name: '归还控制权' })
const image = (page: Page) => page.getByAltText('目标机视频')

async function openConsole(page: Page) {
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  // A streaming MJPEG response need never reach its final load event.
  await expect(image(page)).toHaveJSProperty('naturalWidth', 1280)
  await expect(image(page)).toBeVisible()
  await expect(claim(page)).toBeEnabled()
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

test('两个独立会话交接控制权，失焦时释放按键和鼠标', async ({ page, browser, baseURL }) => {
  const other = await browser.newPage({ baseURL })
  try {
    await openConsole(page)
    await openConsole(other)
    await claim(page).click()
    await expect(release(page)).toBeVisible()
    await expect(claim(other)).toBeDisabled()

    await page.locator('.video-frame').click()
    await page.keyboard.down('Shift')
    await page.keyboard.down('a')
    await page.mouse.down()
    await expectInput(other, true, 2, 1)

    // Headless contexts may both have focus. Dispatch the same event as switching windows.
    await page.evaluate(() => window.dispatchEvent(new Event('blur')))
    await expectInput(other, false, 0, 0)
    await expect(claim(page)).toBeEnabled()
    await claim(other).click()
    await expect(release(other)).toBeVisible()
    await expect(claim(page)).toBeDisabled()
    await other.locator('.video-frame').click()
    await other.keyboard.down('b')
    await expectInput(page, true, 1, 0)
    await other.keyboard.up('b')
    await expectInput(page, true, 0, 0)
    await release(other).click()
    await expectInput(page, false, 0, 0)
    await expect(claim(page)).toBeEnabled()
  } finally {
    await other.close()
  }
})

test('退出会话终止已打开的视频流，重新进入时只读', async ({ page }) => {
  await openConsole(page)
  await claim(page).click()
  await expect(release(page)).toBeVisible()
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
  await expect(claim(page)).toBeEnabled()
  await expectInput(page, false, 0, 0)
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
  offline = true
  await expect(image(page)).toBeHidden()
  await expect(image(page)).not.toHaveAttribute('src', '/video/stream.mjpeg')
  await expect(claim(page)).toBeDisabled()
  offline = false
  await expect(image(page)).toBeVisible()
  await expect(claim(page)).toBeEnabled()
})
