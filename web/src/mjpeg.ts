// The server emits a fixed multipart format. HTTP chunks can split any field
// or contain several frames. Read JPEG bytes by length, never by scanning them
// for boundary strings.
const headerPattern = /^--frame\r\nContent-Type: image\/jpeg\r\nContent-Length: (\d+)\r\nX-Frame-Seq: (\d+)\r\n\r\n$/i
const maxFrameBytes = 8 * 1024 * 1024
class VideoError extends Error {}

async function* frames(reader: ReadableStreamDefaultReader<Uint8Array>) {
  let header = ''
  let sequence = -1
  let part: Uint8Array<ArrayBuffer> | undefined
  let offset = 0
  while (true) {
    const { value, done } = await reader.read()
    if (done) return
    let cursor = 0
    while (cursor < value.length) {
      if (!part) {
        header += String.fromCharCode(value[cursor++])
        if (header.length > 512) throw new VideoError('视频帧头过长')
        if (!header.endsWith('\r\n\r\n')) continue
        const match = headerPattern.exec(header)
        const size = Number(match?.[1])
        const next = Number(match?.[2])
        if (!(size > 0 && size <= maxFrameBytes) || !Number.isSafeInteger(next) || next <= sequence) {
          throw new VideoError('视频帧头无效')
        }
        sequence = next
        part = new Uint8Array(size + 2)
        offset = 0
        header = ''
      }
      const count = Math.min(part.length - offset, value.length - cursor)
      part.set(value.subarray(cursor, cursor + count), offset)
      cursor += count
      offset += count
      if (offset === part.length) {
        if (part[offset - 2] !== 13 || part[offset - 1] !== 10) throw new VideoError('视频帧结尾无效')
        yield { sequence, bytes: part.subarray(0, -2) }
        part = undefined
      }
    }
  }
}

// Drain the multipart response independently of image.decode(). A decoder
// owns one JPEG and the reader retains only the newest complete successor.
// Defer creating the Blob until the consumer actually needs that frame.
async function* latestFrames(body: ReadableStream<Uint8Array>, signal: AbortSignal, monitor: boolean) {
  let pending: { sequence: number; bytes: Uint8Array<ArrayBuffer> } | undefined
  let wake: (() => void) | undefined
  let finished = false
  let failure: unknown
  const reader = body.getReader()
  const notify = () => { wake?.(); wake = undefined }
  signal.addEventListener('abort', notify)
  async function read() {
    try {
      for await (const frame of frames(reader)) {
        if (signal.aborted) break
        pending = frame
        notify()
      }
    } catch (error) {
      failure = error
    } finally {
      finished = true
      notify()
    }
  }
  const reading = read()
  try {
    while (!signal.aborted) {
      if (failure) throw failure
      if (pending) {
        const { sequence, bytes } = pending
        pending = undefined
        yield { sequence, jpeg: new Blob([bytes], { type: 'image/jpeg' }) }
      } else if (finished) {
        return
      } else {
        // A stalled multipart response can stay open between two JPEGs or
        // mid-frame. Let the consumer check capture progress even in silence.
        let timer: number | undefined
        await new Promise<void>(resolve => {
          wake = resolve
          if (monitor) timer = window.setTimeout(notify, 400)
        })
        window.clearTimeout(timer)
        if (!pending && !finished && !signal.aborted) yield null
      }
    }
  } finally {
    signal.removeEventListener('abort', notify)
    // A switch to finite JPEGs leaves the playback signal live. Cancel the
    // old body explicitly so its TCP backlog and viewer slot are discarded.
    // cancel() closes the readable side immediately, but its promise can
    // wait indefinitely for the transport to finish tearing down.
    void reader.cancel().catch(() => {})
    await reading
    reader.releaseLock()
  }
}

// Some Chromium builds can leave decode() pending when compositor ticks
// stop. Decode the same JPEG independently, then stay on that path for this
// connection. The regular frame deadline still applies to both decoders.
async function decodeFrame(image: HTMLImageElement, signal: AbortSignal, useBitmap: boolean) {
  let cancel!: () => void
  const cancelled = new Promise<never>((_, reject) => {
    cancel = () => reject(signal.reason)
    signal.addEventListener('abort', cancel, { once: true })
  })
  let timer: number | undefined
  try {
    if (typeof createImageBitmap !== 'function') {
      await Promise.race([image.decode(), cancelled])
      return false
    }
    if (!useBitmap) {
      const slow = new Promise<boolean>(resolve => {
        timer = window.setTimeout(() => resolve(true), 350)
      })
      useBitmap = await Promise.race([image.decode().then(() => false), slow, cancelled])
    }
    if (useBitmap) {
      // Decode the very image that will be sampled. A load event alone is
      // insufficient evidence that the browser can read its pixels.
      if (!image.complete) {
        const loaded = new Promise<void>((resolve, reject) => {
          image.onload = () => resolve()
          image.onerror = reject
        })
        await Promise.race([loaded, cancelled])
      }
      await Promise.race([createImageBitmap(image).then(bitmap => bitmap.close()), cancelled])
    }
    return useBitmap
  } catch {
    image.removeAttribute('src')
    throw new VideoError('浏览器无法解码视频帧')
  } finally {
    window.clearTimeout(timer)
    image.onload = image.onerror = null
    signal.removeEventListener('abort', cancel)
  }
}

type CaptureSample = () => { seq: number; fps: number } | undefined

async function* videoFrames(signal: AbortSignal, capture: CaptureSample) {
  let last = -1
  let canWait = false
  let pulling = false
  let healthySince: number | undefined
  let nextProbe = 0
  let probeDelay = 5000
  while (!signal.aborted) {
    const start = performance.now()
    // Prefer one persistent multipart response on hardware capture. The
    // explicit opt-in keeps older servers and one-frame probes compatible.
    const headers = new Headers({ Accept: 'image/jpeg, multipart/x-mixed-replace' })
    if (!pulling) headers.set('X-Video-Stream', 'continuous')
    if (canWait) headers.set('X-After-Frame-Seq', String(last))
    const response = await fetch('/video/stream.mjpeg', { cache: 'no-store', signal, headers })
    if (response.status === 429) throw new VideoError('视频连接数已满')
    if (response.status === 503) throw new VideoError('采集画面暂不可用')
    if (!response.ok) throw new VideoError(`视频请求失败（HTTP ${response.status}）`)
    const type = response.headers.get('Content-Type')?.split(';')[0].trim().toLowerCase()
    if (type === 'multipart/x-mixed-replace' && response.body) {
      const canSwitch = !pulling && response.headers.get('X-Frame-Wait') === '1'
      let switchToPull = false
      for await (const frame of latestFrames(response.body, signal, canSwitch)) {
        // A newly opened stream may start with the last single JPEG.
        if (frame && frame.sequence <= last) continue
        const sample = capture()
        // Status is sampled independently and may already be old, so this
        // is a lower bound on network lag. Ignore small arrival jitter.
        if (canSwitch && last >= 0 && sample && sample.fps > 0 &&
            sample.seq - (frame?.sequence ?? last) >= Math.max(3, Math.ceil(sample.fps * 0.35))) {
          switchToPull = true
          break
        }
        if (!frame) continue
        last = frame.sequence
        yield frame
      }
      if (!switchToPull) return
      pulling = canWait = true
      healthySince = undefined
      // A steady stream can sustain the full frame rate even if an HTTP
      // round trip per JPEG cannot. Probe again with bounded backoff.
      if (performance.now() - start >= 10000) probeDelay = 5000
      nextProbe = performance.now() + probeDelay
      probeDelay = Math.min(probeDelay * 2, 30000)
      continue
    }
    if (type !== 'image/jpeg') throw new VideoError('视频响应格式不受支持')
    const length = Number(response.headers.get('Content-Length'))
    const seq = response.headers.get('X-Frame-Seq')
    const sequence = Number(seq)
    if (!seq || !Number.isSafeInteger(sequence) || sequence < 0 ||
        !Number.isSafeInteger(length) || length <= 0 || length > maxFrameBytes) {
      throw new VideoError('视频帧头无效')
    }
    const jpeg = await response.blob()
    if (jpeg.size !== length) throw new VideoError('视频帧不完整')
    canWait = response.headers.get('X-Frame-Wait') === '1'
    // Backpressure extends all the way to the browser. Ask for the latest
    // capture only after decoding this one. Duplicates never reset the watchdog.
    if (sequence > last) {
      last = sequence
      yield { sequence, jpeg }
      if (pulling) {
        // Include decode time. Wait for sustained headroom before trying
        // continuous delivery again, or a brief speed-up can cause flapping.
        const fps = capture()?.fps
        const now = performance.now()
        if (now >= nextProbe) {
          pulling = false
        } else if (fps && now - start <= 1250 / fps) {
          healthySince ??= start
          if (now - healthySince >= 2000) pulling = false
        } else {
          healthySince = undefined
        }
      }
      if (canWait) continue
    } else {
      healthySince = undefined
    }
    // Older servers and proxies that strip the request header may return
    // the same frame immediately. Keep those requests bounded to 10 Hz.
    const wait = 100 - (performance.now() - start)
    if (wait > 0) await new Promise(resolve => window.setTimeout(resolve, wait))
  }
}

export function playMjpeg(
  image: HTMLImageElement,
  onFrame: (sequence: number | null) => void,
  onDark: (dark: boolean) => void,
  onError: (message: string) => void,
  capture: CaptureSample,
) {
  let stopped = false
  let request: AbortController | undefined
  let retry: number | undefined
  let delay = 250
  let url: string | undefined
  let hasFrame = false
  const sample = document.createElement('canvas')
  sample.width = 64
  sample.height = 36
  let context = sample.getContext('2d', { willReadFrequently: true })
  let lastSample = -Infinity
  let darkSince: number | undefined

  function sampleFrame(decoded: HTMLImageElement) {
    const now = performance.now()
    if (!context || now - lastSample < 500) return
    lastSample = now
    context.drawImage(decoded, 0, 0, sample.width, sample.height)
    const pixels = context.getImageData(0, 0, sample.width, sample.height).data
    const dark = pixels.every((value, index) => index % 4 === 3 || value <= 12)
    darkSince = dark ? darkSince ?? now : undefined
    onDark(darkSince !== undefined && now - darkSince >= 2500)
  }

  function clearFrame() {
    image.removeAttribute('src')
    if (url) URL.revokeObjectURL(url)
    url = undefined
    darkSince = undefined
    onDark(false)
    onFrame(null)
    hasFrame = false
  }

  async function connect() {
    if (stopped) return
    const controller = new AbortController()
    request = controller
    const abort = () => controller.abort()
    let deadline = window.setTimeout(abort, 10000)
    let received = 0
    let useBitmap = false
    let clearOnFailure = false
    try {
      for await (const { sequence, jpeg } of videoFrames(controller.signal, capture)) {
        if (controller.signal.aborted) break
        // Keep the displayed image intact while the next JPEG is decoding.
        const next = new Image()
        next.decoding = 'async'
        next.fetchPriority = 'high'
        const nextUrl = URL.createObjectURL(jpeg)
        try {
          next.src = nextUrl
          useBitmap = await decodeFrame(next, controller.signal, useBitmap)
          if (controller.signal.aborted) break
          image.src = nextUrl
          if (url) URL.revokeObjectURL(url)
          url = nextUrl
        } finally {
          if (url !== nextUrl) URL.revokeObjectURL(nextUrl)
        }
        // Pixel readback may be disabled by browser privacy settings.
        // A missing diagnostic must never interrupt playback.
        try { sampleFrame(next) } catch { context = null; onDark(false) }
        // Only a decoded frame in this browser counts as progress.
        if (!received) onError('')
        onFrame(sequence)
        hasFrame = true
        window.clearTimeout(deadline)
        // Overlay routes can pause an established TCP stream during a handoff.
        // Keep the last decoded frame while waiting for recovery.
        deadline = window.setTimeout(abort, 8000)
        if (++received >= 2) delay = 250
      }
      throw new VideoError('视频流已中断')
    } catch (error) {
      if (stopped) return
      const reason = controller.signal.aborted ? (received ? '视频帧超时' : '首帧超时')
        : error instanceof VideoError ? error.message : '视频连接失败'
      clearOnFailure = error instanceof VideoError && (
        /HTTP (401|429|503)/.test(error.message) ||
        /格式|帧头无效|帧不完整|无法解码/.test(error.message)
      )
      onError(reason + '，正在重试…')
    } finally {
      window.clearTimeout(deadline)
      abort()
      if (!stopped) {
        if (!hasFrame || clearOnFailure) clearFrame()
        retry = window.setTimeout(connect, delay)
        delay = Math.min(delay * 2, 4000)
      }
    }
  }

  queueMicrotask(connect)
  return () => {
    stopped = true
    window.clearTimeout(retry)
    request?.abort()
    clearFrame()
    onError('')
  }
}
