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

// The simulator's login budget is shared. Exercise the first session before
// handing it to the next owner, keeping the same WebSocket throughout.
async function checkInputBursts(page: Page) {
  const frames: { seq: number; type: string; payload: Record<string, number | boolean> }[] = []
  const accepted: number[] = []
  const errors: string[] = []
  page.on('websocket', socket => {
    if (new URL(socket.url()).pathname !== '/api/v1/control/ws') return
    socket.on('framesent', ({ payload }) => {
      const message = JSON.parse(payload.toString())
      if (message.type !== 'ping') frames.push(message)
    })
    socket.on('framereceived', ({ payload }) => {
      const message = JSON.parse(payload.toString())
      if (message.type === 'input_ack') accepted.push(message.seq)
      if (message.type === 'input_error') errors.push(message.error)
    })
  })
  await openConsole(page)
  await expect(owner(page)).toBeVisible()
  const frame = page.locator('.video-frame')
  await frame.focus()
  await frame.evaluate(element => {
    const move = (movementX: number, movementY: number) => {
      for (let i = 0; i < 40; i++) {
        element.dispatchEvent(new MouseEvent('mousemove', { bubbles: true, movementX, movementY }))
      }
    }
    const key = (type: string) => element.dispatchEvent(new KeyboardEvent(type, { bubbles: true, code: 'KeyA' }))
    move(1, -1)
    element.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 }))
    move(2, 1)
    key('keydown')
    move(-1, 2)
    key('keyup')
    move(1, 0)
    window.dispatchEvent(new MouseEvent('mouseup', { button: 0 }))
  })
  await expect.poll(() => frames.at(-1)?.payload.down).toBe(false)
  await expect.poll(() => accepted).toEqual(frames.map(frame => frame.seq))
  expect(errors).toEqual([])
  expect(frames.length).toBeLessThan(25)
  // Packet boundaries can vary. Check the pointer position at each action.
  let x = 0
  let y = 0
  const actions = []
  for (const { type, payload } of frames) {
    if (type === 'mouse_move') {
      x += Number(payload.dx)
      y += Number(payload.dy)
    } else {
      actions.push([type, payload, x, y])
    }
  }
  expect(actions).toEqual([
    ['mouse_button', { button: 0, down: true }, 40, -40],
    ['key_down', { usage: 4 }, 120, 0],
    ['key_up', { usage: 4 }, 80, 80],
    ['mouse_button', { button: 0, down: false }, 120, 80],
  ])
  // A fast flick spans multiple HID reports and must finish without a click.
  const flick = frames.length
  await frame.evaluate(element => {
    for (let i = 0; i < 8; i++) element.dispatchEvent(new WheelEvent('wheel', { deltaY: 5 }))
    element.dispatchEvent(new MouseEvent('mousemove', { bubbles: true, movementX: 256 }))
  })
  await expect.poll(() => frames.slice(flick).filter(frame => frame.type === 'mouse_move')
    .reduce((dx, frame) => dx + Number(frame.payload.dx), 0)).toBe(256)
  expect(frames.slice(flick).filter(frame => frame.type === 'mouse_wheel').map(frame => frame.payload))
    .toEqual([{ delta: -1 }])
  // Refocus immediately so the focus guard alone cannot hide a stale timer.
  const start = frames.length
  await frame.evaluate((element: HTMLElement) => {
    const key = (type: string, code: string) => element.dispatchEvent(new KeyboardEvent(type, { bubbles: true, code }))
    key('keydown', 'KeyB')
    for (let i = 0; i < 40; i++) element.dispatchEvent(new MouseEvent('mousemove', { bubbles: true, movementY: 1 }))
    element.blur()
    element.focus()
    key('keydown', 'KeyC')
    key('keyup', 'KeyC')
  })
  await expect.poll(() => frames.at(-1)?.type).toBe('key_up')
  await expect.poll(() => accepted).toEqual(frames.map(frame => frame.seq))
  expect(errors).toEqual([])
  const afterBlur = frames.slice(start)
  expect(afterBlur[0].type).toBe('key_down')
  expect(afterBlur.slice(-3).map(frame => frame.type)).toEqual(['release_all', 'key_down', 'key_up'])
  expect(afterBlur.filter(frame => frame.type === 'mouse_move')
    .reduce((dy, frame) => dy + Number(frame.payload.dy), 0)).toBeLessThan(40)
  await expectInput(page, true, 0, 0)
}

test('前台会话自动接管，失焦释放键鼠并让等待中的会话接管', async ({ page, browser, baseURL }) => {
  const other = await browser.newPage({ baseURL })
  try {
    await test.step('合并高频相对位移，保持拖放和按键顺序并累计触控板滚动', () => checkInputBursts(page))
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
