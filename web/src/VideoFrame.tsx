import { useCallback, useEffect, useImperativeHandle, useRef, useState } from 'react'
import type { KeyboardEvent, Ref } from 'react'

type Props = {
  ref?: Ref<HTMLDivElement>
  available: boolean
  isControl: boolean
  send: (type: string, payload?: Record<string, unknown>) => void
  relinquish: () => void
  onVideoState: (live: boolean) => void
  videoSequence?: number
}

// USB HID keyboard page (0x07). Named rows follow usage order, independent of layout.
const usages = new Map<string, number>()
function row(first: number, codes: string) {
  codes.split(' ').forEach((code, index) => usages.set(code, first + index))
}
for (const letter of 'ABCDEFGHIJKLMNOPQRSTUVWXYZ') {
  usages.set('Key' + letter, 0x04 + letter.charCodeAt(0) - 'A'.charCodeAt(0))
}
row(0x1e, 'Digit1 Digit2 Digit3 Digit4 Digit5 Digit6 Digit7 Digit8 Digit9 Digit0')
row(0x28, 'Enter Escape Backspace Tab Space Minus Equal BracketLeft BracketRight Backslash')
row(0x33, 'Semicolon Quote Backquote Comma Period Slash CapsLock')
row(0x3a, 'F1 F2 F3 F4 F5 F6 F7 F8 F9 F10 F11 F12 PrintScreen ScrollLock Pause')
row(0x49, 'Insert Home PageUp Delete End PageDown ArrowRight ArrowLeft ArrowDown ArrowUp')
row(0x53, 'NumLock NumpadDivide NumpadMultiply NumpadSubtract NumpadAdd NumpadEnter')
row(0x59, 'Numpad1 Numpad2 Numpad3 Numpad4 Numpad5 Numpad6 Numpad7 Numpad8 Numpad9 Numpad0 NumpadDecimal IntlBackslash ContextMenu')
row(0x67, 'NumpadEqual F13 F14 F15 F16 F17 F18 F19 F20 F21 F22 F23 F24')
row(0xe0, 'ControlLeft ShiftLeft AltLeft MetaLeft ControlRight ShiftRight AltRight MetaRight')

function relative(value: number) {
  return Math.max(-127, Math.min(127, Math.round(value)))
}

export default function VideoFrame({ ref, available, isControl, send, relinquish, onVideoState, videoSequence }: Props) {
  const frame = useRef<HTMLDivElement>(null)
  const image = useRef<HTMLImageElement>(null)
  const keys = useRef(new Set<number>())
  const buttons = useRef(new Set<number>())
  const [live, setLive] = useState(false)
  const latestSequence = useRef<number | null>(videoSequence ?? null)
  latestSequence.current = videoSequence ?? null
  const active = isControl && live && available
  useImperativeHandle(ref, () => frame.current!, [])

  const clearInput = useCallback(() => {
    if (isControl && (keys.current.size || buttons.current.size)) send('release_all')
    keys.current.clear()
    buttons.current.clear()
  }, [isControl, send])

  useEffect(() => { onVideoState(live) }, [live, onVideoState])

  useEffect(() => {
    const img = image.current!
    let stopped = false
    let retry: number | undefined
    let generation = 0
    let lastSequence = latestSequence.current
    let lastAdvance = performance.now()
    const connect = () => {
      if (stopped || !available) return
      // A failed multipart response can stay cached by the browser. A unique
      // query value forces a fresh authenticated request after a disconnect.
      img.src = `/video/stream.mjpeg?stream=${Date.now()}-${++generation}`
    }
    const scheduleReconnect = () => {
      if (stopped || retry !== undefined) return
      setLive(false)
      retry = window.setTimeout(() => {
        retry = undefined
        connect()
      }, 100)
    }
    if (!available) {
      img.removeAttribute('src')
      setLive(false)
      return () => { stopped = true }
    }
    connect()
    // Chromium can lose a multipart stream without firing an image error.
    // When the decoded frame is gone, restart with a cache-busting URL.
    const timer = window.setInterval(() => {
      const sequence = latestSequence.current
      if (sequence !== null && sequence !== lastSequence) {
        lastSequence = sequence
        lastAdvance = performance.now()
      }
      if (img.naturalWidth === 0 || img.naturalHeight === 0 ||
          (img.naturalWidth > 0 && sequence !== null && performance.now() - lastAdvance > 4000)) {
        scheduleReconnect()
        lastAdvance = performance.now()
      }
    }, 1000)
    img.onerror = scheduleReconnect
    return () => {
      stopped = true
      window.clearInterval(timer)
      if (retry !== undefined) window.clearTimeout(retry)
      img.onerror = null
    }
  }, [available])

  useEffect(() => {
    const element = frame.current!
    if (!active) {
      clearInput()
      element.blur()
      if (document.pointerLockElement === element) document.exitPointerLock()
      return
    }
    const lockChanged = () => {
      // This frame is the only lock target. A quick Esc can leave both the
      // acquisition and exit events queued with pointerLockElement already null.
      if (document.pointerLockElement === null) {
        document.removeEventListener('pointerlockchange', lockChanged)
        relinquish()
      }
    }
    const mouseUp = (event: MouseEvent) => {
      if (buttons.current.delete(event.button)) send('mouse_button', { button: event.button, down: false })
    }
    const wheel = (event: WheelEvent) => {
      if (document.activeElement !== element || !event.deltaY) return
      event.preventDefault()
      // Positive HID wheel values scroll up. Preserve small trackpad gestures.
      const units = event.deltaMode === WheelEvent.DOM_DELTA_PIXEL ? 40 : 1
      const delta = relative(-event.deltaY / units) || -Math.sign(event.deltaY)
      send('mouse_wheel', { delta })
    }
    document.addEventListener('pointerlockchange', lockChanged)
    window.addEventListener('mouseup', mouseUp, true)
    element.addEventListener('wheel', wheel, { passive: false })
    return () => {
      document.removeEventListener('pointerlockchange', lockChanged)
      window.removeEventListener('mouseup', mouseUp, true)
      element.removeEventListener('wheel', wheel)
    }
  }, [active, clearInput, send, relinquish])

  const key = (event: KeyboardEvent<HTMLDivElement>) => {
    if (!active || document.activeElement !== frame.current) return
    const usage = usages.get(event.code)
    if (usage === undefined) return
    event.preventDefault()
    if (event.type === 'keydown') {
      if (event.repeat || keys.current.has(usage)) return
      keys.current.add(usage)
      send('key_down', { usage })
    } else if (keys.current.delete(usage)) {
      send('key_up', { usage })
    }
  }

  return (
    <div
      ref={frame}
      className="video-frame"
      tabIndex={active ? 0 : -1}
      onKeyDown={key}
      onKeyUp={key}
      onBlur={clearInput}
      onMouseDown={event => {
        if (!active || event.button > 2) return
        event.preventDefault()
        event.currentTarget.focus({ preventScroll: true })
        if (buttons.current.has(event.button)) return
        buttons.current.add(event.button)
        send('mouse_button', { button: event.button, down: true })
      }}
      onMouseMove={event => {
        if (!active || document.activeElement !== frame.current) return
        const dx = relative(event.movementX)
        const dy = relative(event.movementY)
        if (dx || dy) send('mouse_move', { dx, dy })
      }}
      onContextMenu={event => { if (active) event.preventDefault() }}
      onAuxClick={event => { if (active) event.preventDefault() }}
    >
      <img
        ref={image}
        alt="目标机视频"
        src={available ? "/video/stream.mjpeg" : undefined}
        draggable={false}
        style={{ visibility: live && available ? 'visible' : 'hidden' }}
        onLoad={() => setLive(available)}
        onError={() => setLive(false)}
      />
    </div>
  )
}
