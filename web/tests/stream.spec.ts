import { expect, test } from '@playwright/test'

test('状态请求异常不打断视频，释放输入，恢复后自动接管，匿名访问持续可用', async ({ page }) => {
  let statusCode = 503
  let failures = 0
  let streams = 0
  page.on('request', request => {
    if (new URL(request.url()).pathname === '/video/stream.mjpeg') streams++
  })
  await page.route('**/api/v1/status', async route => {
    if (statusCode !== 200) {
      failures++
      return route.fulfill({ status: statusCode, body: '' })
    }
    const status = await (await route.fetch()).json()
    await route.fulfill({ json: { ...status, mode: 'hardware' } })
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const image = page.getByAltText('目标机视频')
  const owner = page.getByText('由你控制', { exact: true })
  const state = async () => (await page.request.get('/api/v1/status')).json()
  await expect.poll(() => failures).toBeGreaterThan(0)
  await expect(image).toBeVisible()
  await expect(page.locator('.workspace')).not.toContainText(/SIMULATOR|采集代理离线/)
  await expect(owner).not.toBeVisible()
  await expect.poll(state).toMatchObject({ lease: { active: false } })

  statusCode = 200
  await expect(owner).toBeVisible({ timeout: 10_000 })
  await page.locator('.video-frame').click()
  await page.keyboard.down('a')
  await expect.poll(state).toMatchObject({ hid: { keys_down: 1 } })

  failures = 0
  statusCode = 503
  await expect.poll(state).toMatchObject({ lease: { active: false }, hid: { keys_down: 0 } })
  await expect(owner).not.toBeVisible()
  const sequence = () => page.locator('.stream-sequence').innerText().then(text => Number(text.slice(1)))
  const before = await sequence()
  // Keep status stale past the old four-second watchdog.
  await expect.poll(() => failures, { timeout: 8000 }).toBeGreaterThanOrEqual(7)
  await expect(page.getByText('设备代理', { exact: true })).toBeVisible()
  await expect(image).toBeVisible()
  expect(await sequence()).toBeGreaterThan(before)
  expect(streams).toBe(1)
  await expect.poll(state).toMatchObject({ lease: { active: false } })
  statusCode = 200
  await expect(owner).toBeVisible()
  statusCode = 401
  await expect(owner).not.toBeVisible()
  await expect(image).toBeVisible()
  await expect(page.getByRole('heading', { name: '本机登录', exact: true })).toHaveCount(0)
})

test('慢首帧后冻结与 EOF 均自动重连，画面和帧号随收到的 JPEG 更新', async ({ page }) => {
  let capture = 9000
  await page.route('**/api/v1/status', async route => {
    const status = await (await route.fetch()).json()
    status.video.seq = ++capture
    await route.fulfill({ json: status })
  })
  await page.addInitScript(() => {
    const original = window.fetch
    let connections = 0
    window.fetch = async (input, init) => {
      const url = input instanceof Request ? input.url : String(input)
      if (new URL(url, location.href).pathname !== '/video/stream.mjpeg') return original(input, init)
      const attempt = ++connections
      const signal = input instanceof Request ? input.signal : init?.signal
      const body = new ReadableStream({
        start(controller) {
          signal?.addEventListener('abort', () => controller.error(signal?.reason))
          const frame = (seq: number, colour: string) => {
            if (signal?.aborted) return
            const canvas = document.createElement('canvas')
            canvas.width = canvas.height = 8
            const context = canvas.getContext('2d')!
            context.fillStyle = colour
            context.fillRect(0, 0, 8, 8)
            const jpeg = atob(canvas.toDataURL('image/jpeg').split(',')[1])
            const part = `--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ${jpeg.length}\r\nX-Frame-Seq: ${seq}\r\n\r\n${jpeg}\r\n`
            // Split the boundary, headers, JPEG payload and final CRLF.
            for (const chunk of [part.slice(0, 2), part.slice(2, 51), part.slice(51, 123), part.slice(123, -1), part.slice(-1)]) {
              controller.enqueue(Uint8Array.from(chunk, c => c.charCodeAt(0)))
            }
          }
          if (attempt === 1) {
            setTimeout(() => frame(1, 'red'), 1600)
          } else if (attempt === 2) {
            frame(2, 'black')
            controller.close()
          } else {
            frame(3, 'lime')
            window.addEventListener('next-frame', () => frame(4, 'blue'), { once: true })
            window.addEventListener('dark-frames', () => {
              let seq = 4
              let colour = '#070707'
              window.addEventListener('wake', () => { colour = 'red' }, { once: true })
              const timer = setInterval(() => frame(++seq, colour), 150)
              signal?.addEventListener('abort', () => clearInterval(timer))
            }, { once: true })
          }
        },
      })
      return new Response(body, { headers: { 'Content-Type': 'multipart/x-mixed-replace; boundary=frame' } })
    }
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const image = page.getByAltText('目标机视频')
  const expectFrame = async (number: number, channel: number) => {
    await expect(page.locator('.stream-sequence')).toHaveText('#' + String(number).padStart(6, '0'), { timeout: 15_000 })
    await expect(image).toBeVisible()
    const pixel = await image.evaluate(element => {
      const context = document.createElement('canvas').getContext('2d')!
      context.drawImage(element as HTMLImageElement, 0, 0)
      return Array.from(context.getImageData(0, 0, 1, 1).data)
    })
    expect(pixel.slice(0, 3).map(value => value > 230)).toEqual([0, 1, 2].map(index => index === channel))
  }
  await expectFrame(1, 0)
  const first = capture
  await expectFrame(3, 1)
  expect(capture).toBeGreaterThan(first)
  await page.evaluate(() => window.dispatchEvent(new Event('next-frame')))
  await expectFrame(4, 2)
  const warning = page.getByText(/持续收到黑帧/)
  await expect(warning).toBeHidden()
  await page.evaluate(() => window.dispatchEvent(new Event('dark-frames')))
  await expect(warning).toBeVisible()
  await expect(image).toBeVisible()
  await page.evaluate(() => window.dispatchEvent(new Event('wake')))
  await expect(warning).toBeHidden()
  await expect(image).toBeVisible()
})

test('单帧解码后才请求下一帧，兼容旧服务，协商后携带帧号并忽略重复帧', async ({ page }) => {
  await page.addInitScript(() => {
    const original = window.fetch
    const decode = HTMLImageElement.prototype.decode
    let decoded = 0
    const decodedAtRequest: [number, string | null][] = []
    Object.assign(window, { decodedAtRequest })
    HTMLImageElement.prototype.decode = async function () {
      await decode.call(this)
      await new Promise(resolve => setTimeout(resolve, 200))
      decoded++
    }
    window.fetch = async (input, init) => {
      const url = input instanceof Request ? input.url : String(input)
      if (new URL(url, location.href).pathname !== '/video/stream.mjpeg') return original(input, init)
      const request = new Request(input, init)
      decodedAtRequest.push([decoded, request.headers.get('X-After-Frame-Seq')])
      const attempt = decodedAtRequest.length
      if (request.headers.get('Accept')?.split(',')[0].trim() !== 'image/jpeg') return new Response(null, { status: 406 })
      if (attempt > 3) {
        await new Promise<void>(resolve => window.addEventListener('expire-video', () => resolve(), { once: true }))
        return new Response(null, { status: 401 })
      }

      // Let the test inspect the previous image while the next JPEG is incomplete.
      const canvas = document.createElement('canvas')
      canvas.width = attempt === 1 ? 16 : 32
      const jpeg = Uint8Array.from(atob(canvas.toDataURL('image/jpeg').split(',')[1]), c => c.charCodeAt(0))
      const body = new ReadableStream({
        start(controller) {
          controller.enqueue(jpeg.subarray(0, 32))
          const finish = () => {
            controller.enqueue(jpeg.subarray(32))
            controller.close()
          }
          if (attempt === 1) setTimeout(finish, 250)
          else if (attempt === 2) window.addEventListener('finish-jpeg', finish, { once: true })
          else finish()
        },
      })
      const headers = new Headers({
        'Content-Type': 'image/jpeg', 'Content-Length': String(jpeg.length), 'X-Frame-Seq': attempt === 1 ? '7' : '25',
      })
      // The first response is from a legacy server. The third simulates
      // a wait expiring while the capture is stalled.
      if (attempt > 1) headers.set('X-Frame-Wait', '1')
      return new Response(body, { headers })
    }
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const progress = () => page.evaluate(() =>
    (window as Window & { decodedAtRequest?: [number, string | null][] }).decodedAtRequest)
  const image = page.getByAltText('目标机视频')
  await expect.poll(progress).toEqual([[0, null], [1, null]])
  await expect(image).toBeVisible()
  await expect(image).toHaveJSProperty('naturalWidth', 16)
  await expect(page.locator('.stream-sequence')).toHaveText('#000007')
  await page.evaluate(() => window.dispatchEvent(new Event('finish-jpeg')))
  await expect.poll(progress).toEqual([[0, null], [1, null], [2, '25'], [2, '25']])
  await expect(image).toHaveJSProperty('naturalWidth', 32)
  await expect(page.locator('.stream-sequence')).toHaveText('#000025')
  await page.evaluate(() => window.dispatchEvent(new Event('expire-video')))
  await expect(page.getByText(/视频请求失败（HTTP 401）/)).toBeVisible()
  await expect(image).toBeHidden()
})

test('视频连接数已满时提示原因并自动重试', async ({ page }) => {
  let full = true
  await page.route('**/video/stream.mjpeg', route => full ? route.fulfill({ status: 429 }) : route.continue())
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const warning = page.getByText(/视频连接数已满/)
  await expect(warning).toBeVisible()
  const owner = page.getByText('由你控制', { exact: true })
  await expect(owner).not.toBeVisible()
  expect(await (await page.request.get('/api/v1/status')).json()).toMatchObject({ lease: { active: false } })
  full = false
  await expect(page.getByAltText('目标机视频')).toBeVisible()
  await expect(warning).toBeHidden()
  await expect(owner).toBeVisible()
})

test('两种解码都卡住时提示首帧超时，重连后仅靠位图解码持续播放并允许控制', async ({ page }) => {
  await page.addInitScript(() => {
    // Edge can leave Image.decode() pending indefinitely for valid JPEGs.
    HTMLImageElement.prototype.decode = () => new Promise<void>(() => {})
    const createBitmap = window.createImageBitmap
    window.createImageBitmap = () => {
      window.createImageBitmap = createBitmap
      return new Promise<ImageBitmap>(() => {})
    }
  })
  let streams = 0
  let resume!: () => void
  const ready = new Promise<void>(resolve => { resume = resolve })
  await page.route('**/video/stream.mjpeg', async route => {
    if (++streams > 1) await ready
    await route.continue()
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const owner = page.getByText('由你控制', { exact: true })
  await expect(page.getByText(/首帧超时/)).toBeVisible({ timeout: 15000 })
  await expect(owner).not.toBeVisible()
  expect(await (await page.request.get('/api/v1/status')).json()).toMatchObject({ lease: { active: false } })
  await expect(page.getByAltText('目标机视频')).toBeHidden()
  resume()
  await expect(page.getByAltText('目标机视频')).toBeVisible()
  await expect(owner).toBeVisible()
  const sequence = () => page.locator('.stream-sequence').innerText().then(text => Number(text.slice(1)))
  const first = await sequence()
  await expect.poll(sequence).toBeGreaterThan(first + 2)
  await expect(page.getByAltText('目标机视频')).toBeVisible()
  expect(streams).toBe(2)
})

test('连续流跳过解码期间积压的旧帧，仅显示最新完整帧', async ({ page }) => {
  await page.addInitScript(() => {
    const original = window.fetch
    const decode = HTMLImageElement.prototype.decode
    const widths: number[] = []
    Object.assign(window, { widths })
    let stream: ReadableStreamDefaultController<Uint8Array>
    function part(seq: number) {
      const canvas = document.createElement('canvas')
      canvas.width = seq
      canvas.height = 8
      const data = atob(canvas.toDataURL('image/jpeg').split(',')[1])
      return `--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ${data.length}\r\nX-Frame-Seq: ${seq}\r\n\r\n${data}\r\n`
    }
    const bytes = (data: string) => Uint8Array.from(data, c => c.charCodeAt(0))
    HTMLImageElement.prototype.decode = async function () {
      await decode.call(this)
      widths.push(this.naturalWidth)
      if (widths.length !== 1) return
      // A burst across two chunks, ending in the middle of frame 13.
      stream.enqueue(bytes(part(2) + part(3)))
      stream.enqueue(bytes(Array.from({ length: 9 }, (_, i) => part(i + 4)).join('') + part(13).slice(0, 50)))
      window.addEventListener('finish-part', () => stream.enqueue(bytes(part(13).slice(50))), { once: true })
      await new Promise(resolve => setTimeout(resolve, 80))
    }
    window.fetch = async (input, init) => {
      if (input !== '/video/stream.mjpeg') return original(input, init)
      return new Response(new ReadableStream({
        start(controller) {
          stream = controller
          stream.enqueue(bytes(part(1)))
        },
      }), { headers: { 'Content-Type': 'multipart/x-mixed-replace; boundary=frame' } })
    }
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const image = page.getByAltText('目标机视频')
  await expect(image).toHaveJSProperty('naturalWidth', 12)
  await expect(page.locator('.stream-sequence')).toHaveText('#000012')
  await page.evaluate(() => window.dispatchEvent(new Event('finish-part')))
  await expect(image).toHaveJSProperty('naturalWidth', 13)
  expect(await page.evaluate(() => (window as Window & { widths?: number[] }).widths)).toEqual([1, 12, 13])
})

for (const highRtt of [false, true]) {
  test(highRtt ? '高往返延迟下旧流取消挂起也能恢复连续流' : '弱网时自动跳到最新帧，带宽恢复后回到连续流，控制权不中断', async ({ page }) => {
    let releases = 0
    page.on('request', request => {
      if (request.method() === 'DELETE' && request.url().endsWith('/control/lease')) releases++
    })
    await page.addInitScript((highRtt: boolean) => {
      const original = window.fetch
      const trace = { streams: 0, cancelled: 0, pulls: 0, firstAfter: '', lag: 0, recovered: false }
      Object.assign(window, { trace })
      const canvas = document.createElement('canvas')
      canvas.width = canvas.height = 8
      const jpeg = atob(canvas.toDataURL('image/jpeg').split(',')[1])
      const bytes = (data: string) => Uint8Array.from(data, c => c.charCodeAt(0))
      const start = performance.now()
      const captured = () => 100 + Math.floor((performance.now() - start) / 100)
      window.addEventListener('recover', () => { trace.recovered = true })
      window.fetch = async (input, init) => {
        if (input === '/api/v1/status') {
          const status = await (await original(input, init)).json()
          return Response.json({ ...status, mode: 'hardware', video: { ...status.video, seq: captured(), fps: 10 } })
        }
        if (input !== '/video/stream.mjpeg') return original(input, init)
        const request = new Request(input, init)
        if (request.headers.get('X-Video-Stream') === 'continuous') {
          trace.streams++
          let seq = captured()
          let timer: number
          const stop = () => { clearInterval(timer); trace.cancelled++ }
          const body = new ReadableStream({
            start(controller) {
              const emit = () => {
                const part = `--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ${jpeg.length}\r\nX-Frame-Seq: ${seq++}\r\n\r\n${jpeg}\r\n`
                controller.enqueue(bytes(part))
              }
              emit()
              timer = window.setInterval(emit, trace.recovered ? 100 : 200)
              request.signal.addEventListener('abort', stop, { once: true })
            },
            cancel() {
              stop()
              if (highRtt) return new Promise<void>(() => {})
            },
          })
          return new Response(body, { headers: {
            'Content-Type': 'multipart/x-mixed-replace; boundary=frame', 'X-Frame-Wait': '1',
          } })
        }
        if (!trace.pulls++) trace.firstAfter = request.headers.get('X-After-Frame-Seq') ?? ''
        const seq = captured()
        await new Promise(resolve => setTimeout(resolve, trace.recovered && !highRtt ? 100 : 200))
        return new Response(bytes(jpeg), { headers: {
          'Content-Type': 'image/jpeg', 'Content-Length': String(jpeg.length),
          'X-Frame-Seq': String(seq), 'X-Frame-Wait': '1',
        } })
      }
      window.setInterval(() => {
        const displayed = Number(document.querySelector('.stream-sequence')?.textContent?.slice(1))
        if (displayed) trace.lag = captured() - displayed
      }, 50)
    }, highRtt)
    await page.goto('/', { waitUntil: 'domcontentloaded' })
    const trace = () => page.evaluate(() => (window as Window & {
      trace?: { streams: number; cancelled: number; pulls: number; firstAfter: string; lag: number }
    }).trace!)
    const owner = page.getByText('由你控制', { exact: true })
    await expect(owner).toBeVisible()
    await expect.poll(async () => (await trace()).cancelled, { timeout: 4500 }).toBe(1)
    await expect.poll(async () => (await trace()).pulls).toBeGreaterThan(3)
    expect(Number((await trace()).firstAfter)).toBeGreaterThanOrEqual(100)
    expect((await trace()).lag).toBeLessThanOrEqual(5)
    await page.evaluate(() => window.dispatchEvent(new Event('recover')))
    await expect.poll(async () => (await trace()).streams, { timeout: 7500 }).toBe(2)
    await expect.poll(async () => (await trace()).lag).toBeLessThanOrEqual(2)
    await expect(owner).toBeVisible()
    expect(releases).toBe(0)
  })
}

test('静默停流时仅在采集继续后切到新帧，不清空画面或释放控制', async ({ page }) => {
  let releases = 0
  page.on('request', req => {
    if (req.method() === 'DELETE' && req.url().endsWith('/control/lease')) releases++
  })
  await page.addInitScript(() => {
    const original = window.fetch
    const trace = { polls: 0, streams: 0, cancelled: 0, after: '', blank: false, seq: 100 }
    Object.assign(window, { trace })
    const canvas = document.createElement('canvas')
    const jpeg = (width: number) => {
      canvas.width = width
      return atob(canvas.toDataURL('image/jpeg').split(',')[1])
    }
    const bytes = (data: string) => Uint8Array.from(data, c => c.charCodeAt(0))
    window.addEventListener('capture-progress', () => {
      trace.seq = 145
      const image = document.querySelector('.video-frame img')!
      new MutationObserver(() => {
        if (!image.hasAttribute('src') || getComputedStyle(image).visibility === 'hidden') trace.blank = true
      }).observe(image, { attributes: true })
    }, { once: true })
    window.fetch = async (input, init) => {
      if (input === '/api/v1/status') {
        const status = await (await original(input, init)).json()
        trace.polls++
        return Response.json({ ...status, mode: 'hardware', video: { ...status.video, seq: trace.seq, fps: 30 } })
      }
      if (input !== '/video/stream.mjpeg') return original(input, init)
      const headers = new Headers(init?.headers)
      if (headers.has('X-Video-Stream')) {
        trace.streams++
        const data = jpeg(16)
        return new Response(new ReadableStream({
          start(controller) {
            const part = `--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ${data.length}\r\nX-Frame-Seq: 100\r\n\r\n${data}\r\n`
            controller.enqueue(bytes(part + '--frame\r\nContent-Type: image/jpeg\r\n'))
          },
          cancel() { trace.cancelled++ },
        }), { headers: { 'Content-Type': 'multipart/x-mixed-replace; boundary=frame', 'X-Frame-Wait': '1' } })
      }
      trace.after ||= headers.get('X-After-Frame-Seq') ?? ''
      const data = jpeg(32)
      await new Promise(resolve => setTimeout(resolve, 60))
      return new Response(bytes(data), { headers: {
        'Content-Type': 'image/jpeg', 'Content-Length': String(data.length),
        'X-Frame-Seq': String(trace.seq), 'X-Frame-Wait': '1',
      } })
    }
  })
  const trace = () => page.evaluate(() => (window as Window & {
    trace?: { polls: number; streams: number; cancelled: number; after: string; blank: boolean }
  }).trace!)
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const image = page.getByAltText('目标机视频')
  const owner = page.getByText('由你控制', { exact: true })
  await expect(owner).toBeVisible()
  await expect(image).toHaveJSProperty('naturalWidth', 16)
  await expect.poll(async () => (await trace()).polls, { intervals: [100] }).toBeGreaterThanOrEqual(2)
  expect(await trace()).toMatchObject({ streams: 1, cancelled: 0, after: '' })
  await page.evaluate(() => window.dispatchEvent(new Event('capture-progress')))
  await expect(image).toHaveJSProperty('naturalWidth', 32, { timeout: 1800 })
  await expect(page.locator('.stream-sequence')).toHaveText('#000145')
  expect(await trace()).toMatchObject({ streams: 1, cancelled: 1, after: '100', blank: false })
  await expect(owner).toBeVisible()
  expect(releases).toBe(0)
})

test('网络瞬断重连期间保留最后画面，恢复后继续播放', async ({ page }) => {
  await page.addInitScript(() => {
    const original = window.fetch
    let streams = 0
    const canvas = document.createElement('canvas')
    const bytes = (data: string) => Uint8Array.from(data, c => c.charCodeAt(0))
    const jpeg = (width: number) => {
      canvas.width = width
      canvas.height = 8
      return atob(canvas.toDataURL('image/jpeg').split(',')[1])
    }
    const part = (sequence: number, width: number) => {
      const data = jpeg(width)
      return `--frame\r\nContent-Type: image/jpeg\r\nContent-Length: ${data.length}\r\nX-Frame-Seq: ${sequence}\r\n\r\n${data}\r\n`
    }
    Object.assign(window, { streamReconnects: () => streams })
    window.fetch = async (input, init) => {
      if (input !== '/video/stream.mjpeg') return original(input, init)
      streams++
      const attempt = streams
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(bytes(part(attempt, attempt === 1 ? 16 : 32)))
          if (attempt > 1) window.setTimeout(() => controller.close(), 50)
        },
      })
      return new Response(body, {
        headers: { 'Content-Type': 'multipart/x-mixed-replace; boundary=frame', 'X-Frame-Wait': '1' },
      })
    }
  })
  await page.goto('/', { waitUntil: 'domcontentloaded' })
  const image = page.getByAltText('目标机视频')
  await expect(image).toHaveJSProperty('naturalWidth', 16)
  await expect.poll(() => page.evaluate(() => (window as Window & { streamReconnects?: () => number }).streamReconnects?.())).toBe(1)
  await expect.poll(async () => image.getAttribute('src')).not.toBeNull()
  await page.waitForTimeout(7000)
  await expect(image).toHaveJSProperty('naturalWidth', 16)
  await expect.poll(() => page.evaluate(() => (window as Window & { streamReconnects?: () => number }).streamReconnects?.()), { timeout: 4000 }).toBeGreaterThan(1)
  await expect(image).toHaveJSProperty('naturalWidth', 32, { timeout: 4000 })
})
