import { useCallback, useEffect, useImperativeHandle, useLayoutEffect, useMemo, useRef, useState } from 'react'
import type { KeyboardEvent, Ref } from 'react'
import { playMjpeg } from './mjpeg'

type Props = {
  ref?: Ref<HTMLDivElement>
  available: boolean
  capture?: { seq: number; fps: number }
  isControl: boolean
  send: (type: string, payload?: Record<string, unknown>) => void
  pause: () => void
  resume: () => void
  live: boolean
  onFrame: (sequence: number | null) => void
  onError: (message: string) => void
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

// Send the leading movement immediately. Coalesce faster samples, retaining
// at most four HID reports so a fast flick cannot create a long tail.
function pointerInput(send: Props['send']) {
  const interval = 8
  const maxPending = 4 * 127
  let x = 0, y = 0, next = 0
  let timer: number | undefined
  let pixels = 0, lastWheel = 0

  function report() {
    // Split large movements along their original direction.
    const parts = Math.ceil(Math.max(Math.abs(x), Math.abs(y)) / 127)
    const dx = Math.round(x / parts), dy = Math.round(y / parts)
    x -= dx
    y -= dy
    next = performance.now() + interval
    send('mouse_move', { dx, dy })
  }
  function schedule() {
    timer = undefined
    if (!x && !y) return
    if (performance.now() >= next) report()
    if (x || y) timer = window.setTimeout(schedule, Math.ceil(next - performance.now()))
  }
  function flush() {
    window.clearTimeout(timer)
    timer = undefined
    while (x || y) report()
  }
  return {
    move(dx: number, dy: number) {
      x = Math.max(-maxPending, Math.min(maxPending, x + Math.round(dx)))
      y = Math.max(-maxPending, Math.min(maxPending, y + Math.round(dy)))
      if (timer === undefined) schedule()
    },
    wheel(event: WheelEvent) {
      let units = event.deltaY
      if (event.deltaMode === WheelEvent.DOM_DELTA_PIXEL) {
        const now = performance.now()
        if (now - lastWheel > 200 || pixels * units < 0) pixels = 0
        lastWheel = now
        pixels += units
        units = Math.trunc(pixels / 40)
        pixels %= 40
      } else {
        pixels = 0
      }
      const delta = Math.max(-127, Math.min(127, Math.round(-units)))
      if (!delta) return
      flush()
      send('mouse_wheel', { delta })
    },
    flush,
    reset() {
      window.clearTimeout(timer)
      timer = undefined
      x = y = next = pixels = 0
    },
  }
}

export default function VideoFrame({ ref, available, capture, isControl, send, pause, resume, live, onFrame, onError }: Props) {
  const frame = useRef<HTMLDivElement>(null)
  const image = useRef<HTMLImageElement>(null)
  const [dark, setDark] = useState(false)
  const keys = useRef(new Set<number>())
  const buttons = useRef(new Set<number>())
  const pointer = useMemo(() => pointerInput(send), [send])
  const active = isControl && live && available
  useImperativeHandle(ref, () => frame.current!, [])

  const clearInput = useCallback(() => {
    pointer.reset()
    if (isControl && (keys.current.size || buttons.current.size)) send('release_all')
    keys.current.clear()
    buttons.current.clear()
  }, [isControl, pointer, send])

  // Status samples must not restart an active video connection.
  const latestCapture = useRef(capture)
  useLayoutEffect(() => { latestCapture.current = capture }, [capture])
  useEffect(() => {
    if (available) return playMjpeg(image.current!, onFrame, setDark, onError, () => latestCapture.current)
  }, [available, onFrame, onError])

  useLayoutEffect(() => {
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
        pointer.reset()
        pause()
      }
    }
    const mouseUp = (event: MouseEvent) => {
      if (!buttons.current.delete(event.button)) return
      pointer.flush()
      send('mouse_button', { button: event.button, down: false })
    }
    const wheel = (event: WheelEvent) => {
      if (document.activeElement !== element || !event.deltaY) return
      event.preventDefault()
      pointer.wheel(event)
    }
    document.addEventListener('pointerlockchange', lockChanged)
    window.addEventListener('mouseup', mouseUp, true)
    element.addEventListener('wheel', wheel, { passive: false })
    return () => {
      clearInput()
      document.removeEventListener('pointerlockchange', lockChanged)
      window.removeEventListener('mouseup', mouseUp, true)
      element.removeEventListener('wheel', wheel)
    }
  }, [active, clearInput, pointer, send, pause])

  const key = (event: KeyboardEvent<HTMLDivElement>) => {
    if (!active || document.activeElement !== frame.current) return
    const usage = usages.get(event.code)
    if (usage === undefined) return
    event.preventDefault()
    if (event.type === 'keydown') {
      if (event.repeat || keys.current.has(usage)) return
      pointer.flush()
      keys.current.add(usage)
      send('key_down', { usage })
    } else if (keys.current.delete(usage)) {
      pointer.flush()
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
        if (event.button > 2) return
        if (!active) {
          // A click after Esc resumes control without replaying that click.
          if (live) resume()
          return
        }
        event.preventDefault()
        event.currentTarget.focus({ preventScroll: true })
        if (buttons.current.has(event.button)) return
        pointer.flush()
        buttons.current.add(event.button)
        send('mouse_button', { button: event.button, down: true })
      }}
      onMouseMove={event => {
        if (!active || document.activeElement !== frame.current) return
        pointer.move(event.movementX, event.movementY)
      }}
      onContextMenu={event => { if (active) event.preventDefault() }}
      onAuxClick={event => { if (active) event.preventDefault() }}
    >
      <img
        ref={image}
        alt="目标机视频"
        draggable={false}
        decoding="async"
        fetchPriority="high"
        style={{ visibility: live && available ? 'visible' : 'hidden' }}
      />
      {live && dark && <span className="video-dark" role="status">持续收到黑帧，请检查目标机是否休眠或 HDMI 输出是否正常</span>}
    </div>
  )
}
