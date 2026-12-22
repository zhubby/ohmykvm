// The server emits a fixed multipart format. HTTP chunks can split any field
// or contain several frames. Read JPEG bytes by length, never by scanning them
// for boundary strings.
const headerPattern = /^--frame\r\nContent-Type: image\/jpeg\r\nContent-Length: (\d+)\r\nX-Frame-Seq: (\d+)\r\n\r\n$/i
const maxFrameBytes = 8 * 1024 * 1024

async function* frames(body: ReadableStream<Uint8Array>) {
  const reader = body.getReader()
  let header = ''
  let sequence = -1
  let part: Uint8Array<ArrayBuffer> | undefined
  let offset = 0
  try {
    while (true) {
      const { value, done } = await reader.read()
      if (done) return
      let cursor = 0
      while (cursor < value.length) {
        if (!part) {
          header += String.fromCharCode(value[cursor++])
          if (header.length > 512) throw new Error('Oversized MJPEG header')
          if (!header.endsWith('\r\n\r\n')) continue
          const match = headerPattern.exec(header)
          const size = Number(match?.[1])
          const next = Number(match?.[2])
          if (!(size > 0 && size <= maxFrameBytes) || !Number.isSafeInteger(next) || next <= sequence) {
            throw new Error('Invalid MJPEG header')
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
          if (part[offset - 2] !== 13 || part[offset - 1] !== 10) throw new Error('Invalid MJPEG trailer')
          yield { sequence, jpeg: new Blob([part.subarray(0, -2)], { type: 'image/jpeg' }) }
          part = undefined
        }
      }
    }
  } finally {
    reader.releaseLock()
  }
}

export function playMjpeg(
  image: HTMLImageElement,
  onFrame: (sequence: number | null) => void,
  onSessionEnd: () => void,
  onDark: (dark: boolean) => void,
) {
  let stopped = false
  let request: AbortController | undefined
  let retry: number | undefined
  let delay = 250
  let url: string | undefined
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
  }

  async function connect() {
    if (stopped) return
    const controller = new AbortController()
    request = controller
    const abort = () => controller.abort()
    let deadline = window.setTimeout(abort, 10000)
    let received = 0
    try {
      const response = await fetch('/video/stream.mjpeg', { cache: 'no-store', signal: controller.signal })
      if (stopped) return
      if (response.status === 401) {
        stopped = true
        onSessionEnd()
        return
      }
      if (!response.ok || !response.body) throw new Error('Video unavailable')
      for await (const { sequence, jpeg } of frames(response.body)) {
        if (controller.signal.aborted) break
        // Keep the displayed image intact while the next JPEG is decoding.
        const next = new Image()
        const nextUrl = URL.createObjectURL(jpeg)
        try {
          next.src = nextUrl
          await next.decode()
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
        onFrame(sequence)
        window.clearTimeout(deadline)
        deadline = window.setTimeout(abort, 4000)
        if (++received >= 2) delay = 250
      }
    } catch {
      // Network errors, malformed frames and stalled reads all need a new stream.
    } finally {
      window.clearTimeout(deadline)
      abort()
      if (!stopped) {
        clearFrame()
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
  }
}
