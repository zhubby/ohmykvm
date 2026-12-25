import { useCallback, useEffect, useRef, useState } from 'react'

type Status = {
  mode?: string
  video: { seq: number; width: number; height: number; fps: number; viewers: number; state?: string; reason?: string }
  hid: { keys_down: number; buttons_down: number; reports: number }
  lease: { active: boolean; ttl_ms: number }
}

type Connection = { id: string; socket: WebSocket }
type Lease = { id: string; seq: number; socket: WebSocket }
type InputLatency = { roundTripMs: number; processingUs: number | null }

function csrfToken() {
  return document.cookie.split('; ').find(value => value.startsWith('ohmykvm_csrf='))?.slice('ohmykvm_csrf='.length)
}

function leaseRequest(method: 'POST' | 'DELETE', body: Record<string, string>) {
  const csrf = csrfToken()
  return fetch('/api/v1/control/lease', {
    method,
    headers: { 'Content-Type': 'application/json', ...(csrf ? { 'X-CSRF-Token': csrf } : {}) },
    body: JSON.stringify(body),
    keepalive: method === 'DELETE',
    signal: AbortSignal.timeout(3000),
  })
}

function inForeground() {
  return !document.hidden && document.hasFocus()
}

export function useControl(enabled: boolean) {
  const [status, setStatus] = useState<Status | null>(null)
  const [mode, setMode] = useState<string>()
  const [statusFailed, setStatusFailed] = useState(false)
  const [online, setOnline] = useState(false)
  const [foreground, setForeground] = useState(inForeground)
  const [paused, setPaused] = useState(false)
  const [denied, setDenied] = useState(false)
  const inFlight = useRef(false)
  const retryAt = useRef(0)
  const [activeLease, setActiveLease] = useState<Lease | null>(null)
  const isControl = !!activeLease
  const [rtt, setRtt] = useState<number | null>(null)
  const [inputLatency, setInputLatency] = useState<InputLatency | null>(null)
  const [notice, setNotice] = useState('正在连接控制通道')
  const connection = useRef<Connection | null>(null)
  const lease = useRef<Lease | null>(null)
  const attempt = useRef(0)
  const pendingInput = useRef(new Map<string, number>())
  const latestInputLatency = useRef<InputLatency | null>(null)
  const lastInputMetricUpdate = useRef(0)

  const send = useCallback((type: string, payload: Record<string, unknown> = {}) => {
    const current = lease.current
    if (!current || current.socket.readyState !== WebSocket.OPEN) return
    // Do not queue stale movement ahead of button releases and heartbeats.
    if ((type === 'mouse_move' || type === 'mouse_wheel') && current.socket.bufferedAmount >= 2048) return
    const requestId = crypto.randomUUID()
    if (type !== 'ping') {
      pendingInput.current.set(requestId, performance.now())
      // A disconnected or stalled peer must never retain an unbounded map.
      while (pendingInput.current.size > 256) {
        const oldest = pendingInput.current.keys().next().value
        if (oldest === undefined) break
        pendingInput.current.delete(oldest)
      }
    }
    current.socket.send(JSON.stringify({
      version: 1, type, payload, seq: ++current.seq, lease_id: current.id,
      request_id: requestId, sent_at: Date.now(),
    }))
  }, [])

  // A queued pointer callback must never pick up a newly granted lease.
  const sendInput = useCallback((type: string, payload?: Record<string, unknown>) => {
    if (activeLease && activeLease === lease.current) send(type, payload)
  }, [activeLease, send])

  const clear = useCallback(() => {
    attempt.current++
    lease.current = null
    setActiveLease(null)
    setRtt(null)
    pendingInput.current.clear()
    latestInputLatency.current = null
    lastInputMetricUpdate.current = 0
    setInputLatency(null)
  }, [])

  const relinquish = useCallback(() => {
    const current = lease.current
    send('release_all')
    clear()
    if (!current) return
    setNotice('键鼠已释放')
    void leaseRequest('DELETE', { lease_id: current.id }).then(response => {
      if (connection.current?.socket !== current.socket) return
      if (!response.ok && response.status !== 404) throw new Error()
    }).catch(() => {
      // An unconfirmed release must not keep the old connection alive.
      if (!lease.current) current.socket.close()
    })
  }, [clear, send])

  const pause = useCallback(() => {
    setPaused(true)
    relinquish()
  }, [relinquish])
  const resume = useCallback(() => {
    if (inForeground()) {
      setForeground(true)
      setPaused(false)
    }
  }, [])

  const ready = enabled && foreground && !paused && !denied && online && !!status &&
    (!status.video.state || status.video.state === 'available')
  useEffect(() => {
    if (!ready) {
      relinquish()
      return
    }
    // Each fresh status sample can retry a failed grant. Do not retry on
    // every render, compete with a known owner, or queue overlapping POSTs.
    const target = connection.current
    if (!target || lease.current || inFlight.current || status.lease.active ||
        !inForeground() || performance.now() < retryAt.current) return
    const ticket = ++attempt.current
    inFlight.current = true
    const claim = async () => {
      try {
        const response = await leaseRequest('POST', { connection_id: target.id })
        if (!response.ok) {
          if (ticket !== attempt.current) return
          if (response.status === 403) {
            setDenied(true)
            return
          }
          if (response.status === 409) {
            setNotice('其他会话正在控制，等待空闲')
            return
          }
          retryAt.current = performance.now() + 3000
          setNotice(response.status === 503 ? 'USB 键鼠未就绪，正在重试' : '键鼠连接失败，正在重试')
          return
        }
        const { lease_id } = await response.json()
        // A grant can arrive after blur, a video outage or a socket change.
        if (ticket !== attempt.current || connection.current !== target || !inForeground()) {
          await leaseRequest('DELETE', { lease_id })
          return
        }
        lease.current = { id: lease_id, seq: 0, socket: target.socket }
        setActiveLease(lease.current)
        setNotice('键鼠已连接')
        send('ping')
      } catch {
        if (ticket === attempt.current) {
          retryAt.current = performance.now() + 3000
          setNotice('无法确认键鼠连接，正在重试')
        }
      } finally {
        inFlight.current = false
      }
    }
    void claim()
  }, [ready, status, relinquish, send])

  useEffect(() => {
    let stopped = false
    let retry: number
    let socket: WebSocket
    const connect = () => {
      const url = new URL('/api/v1/control/ws', location.href)
      url.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:'
      socket = new WebSocket(url)
      socket.onmessage = event => {
        if (stopped) return
        const msg = JSON.parse(event.data)
        if (msg.type === 'ready') {
          connection.current = { id: msg.connection_id, socket }
          setOnline(true)
          setNotice('控制通道已连接')
          return
        }
        if (!lease.current || lease.current.socket !== socket) return
        if (msg.request_id && msg.lease_id === lease.current.id) {
          const started = pendingInput.current.get(msg.request_id)
          if (started !== undefined) {
            pendingInput.current.delete(msg.request_id)
            if (msg.type === 'input_ack') {
              const sample: InputLatency = {
                roundTripMs: Math.max(0, Math.round(performance.now() - started)),
                processingUs: Number.isSafeInteger(msg.processing_us) ? msg.processing_us : null,
              }
              latestInputLatency.current = sample
              const now = performance.now()
              // Pointer motion can be acknowledged at 150 Hz. Updating React
              // state for each ack would add work to the input path.
              if (now - lastInputMetricUpdate.current >= 100) {
                lastInputMetricUpdate.current = now
                setInputLatency(sample)
              }
            }
          }
        }
        if (msg.type === 'input_error' && msg.error === 'rate_limited') {
          if (msg.lease_id && msg.lease_id !== lease.current.id) return
          // Older servers did not identify which event was rejected. A
          // rejected key-up must not leave a key down until expiry.
          if (msg.lease_revoked || !msg.input_type) {
            pause()
            setNotice('输入过快，已暂停键鼠')
          } else {
            setNotice('输入过快，部分操作未执行')
          }
          return
        }
        if (msg.lease_id !== lease.current.id) return
        if (msg.type === 'pong') setRtt(Math.max(0, Date.now() - msg.sent_at))
        if (msg.type === 'lease_expired' || ['lease_invalid', 'no_lease', 'hid_unavailable'].includes(msg.error)) {
          clear()
          if (msg.error === 'hid_unavailable') {
            retryAt.current = performance.now() + 3000
            setNotice('USB 键鼠未就绪，正在重试')
          } else {
            // Respect the server's idle and absolute lease limits.
            setPaused(true)
            setNotice('键鼠已释放')
          }
        } else if (msg.type === 'input_error') {
          setNotice(msg.error === 'key_rollover' ? '普通键最多同时按下 6 个' : '输入被拒绝 · ' + msg.error)
        }
      }
      socket.onclose = () => {
        if (stopped) return
        connection.current = null
        clear()
        setOnline(false)
        setNotice('控制通道断开，正在重连')
        retry = window.setTimeout(connect, 1200)
      }
    }
    connect()
    return () => {
      stopped = true
      window.clearTimeout(retry)
      connection.current = null
      lease.current = null
      attempt.current++
      socket.close()
    }
  }, [clear, pause])

  useEffect(() => {
    let stopped = false
    let timer: number
    const refresh = async () => {
      try {
        const response = await fetch('/api/v1/status', { signal: AbortSignal.timeout(2500) })
        if (stopped) return
        if (!response.ok) throw new Error()
        const current: Status = await response.json()
        if (stopped) return
        if (!current?.video || !current.hid || !current.lease) throw new Error()
        setStatus(current)
        setMode(current.mode)
        setStatusFailed(false)
      } catch {
        if (stopped) return
        // Stale telemetry cannot authorize input. Clear the lease until status recovers.
        setStatus(null)
        setStatusFailed(true)
        relinquish()
      }
      if (!stopped) timer = window.setTimeout(refresh, 800)
    }
    void refresh()
    return () => {
      stopped = true
      window.clearTimeout(timer)
    }
  }, [relinquish])

  useEffect(() => {
    const background = () => {
      setForeground(false)
      relinquish()
    }
    const visibility = () => { if (inForeground()) resume(); else background() }
    window.addEventListener('blur', background)
    window.addEventListener('pagehide', background)
    window.addEventListener('focus', resume)
    window.addEventListener('pageshow', visibility)
    document.addEventListener('visibilitychange', visibility)
    return () => {
      window.removeEventListener('blur', background)
      window.removeEventListener('pagehide', background)
      window.removeEventListener('focus', resume)
      window.removeEventListener('pageshow', visibility)
      document.removeEventListener('visibilitychange', visibility)
    }
  }, [relinquish, resume])

  useEffect(() => {
    if (!isControl) return
    const timer = window.setInterval(() => send('ping'), 1000)
    return () => window.clearInterval(timer)
  }, [isControl, send])

  return { status, mode, statusFailed, online, foreground, paused, denied, isControl, notice, rtt, inputLatency, send: sendInput, pause, resume, relinquish }
}
