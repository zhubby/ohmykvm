import { useCallback, useEffect, useRef, useState } from 'react'

type Status = {
  mode?: string
  video: { seq: number; width: number; height: number; fps: number; viewers: number; state?: string; reason?: string }
  hid: { keys_down: number; buttons_down: number; reports: number }
  lease: { active: boolean; ttl_ms: number }
}

type Connection = { id: string; socket: WebSocket }
type Lease = { id: string; seq: number; socket: WebSocket }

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

export function useControl(onSessionEnd: () => void) {
  const [status, setStatus] = useState<Status | null>(null)
  const [mode, setMode] = useState<string>()
  const [statusFailed, setStatusFailed] = useState(false)
  const [online, setOnline] = useState(false)
  const [pending, setPending] = useState(false)
  const [isControl, setIsControl] = useState(false)
  const [rtt, setRtt] = useState<number | null>(null)
  const [notice, setNotice] = useState('正在连接控制通道')
  const connection = useRef<Connection | null>(null)
  const lease = useRef<Lease | null>(null)
  const attempt = useRef(0)

  const send = useCallback((type: string, payload: Record<string, unknown> = {}) => {
    const current = lease.current
    if (!current || current.socket.readyState !== WebSocket.OPEN) return
    current.socket.send(JSON.stringify({
      version: 1, type, payload, seq: ++current.seq, lease_id: current.id,
      request_id: crypto.randomUUID(), sent_at: Date.now(),
    }))
  }, [])

  const clear = useCallback(() => {
    attempt.current++
    lease.current = null
    setPending(false)
    setIsControl(false)
    setRtt(null)
  }, [])

  const relinquish = useCallback(() => {
    const current = lease.current
    send('release_all')
    clear()
    if (!current) return
    setNotice('已停止输入，正在归还控制权')
    const ticket = attempt.current
    void leaseRequest('DELETE', { lease_id: current.id }).then(response => {
      if (attempt.current !== ticket) return
      if (response.status === 401) return onSessionEnd()
      if (!response.ok && response.status !== 404) throw new Error()
      setNotice('控制权已归还')
    }).catch(() => {
      if (attempt.current === ticket) {
        current.socket.close()
        setNotice('归还未确认，已断开控制通道')
      }
    })
  }, [clear, send, onSessionEnd])

  const claim = async () => {
    const target = connection.current
    if (!status || !target || pending || lease.current) return
    const ticket = ++attempt.current
    setPending(true)
    try {
      const response = await leaseRequest('POST', { connection_id: target.id })
      if (!response.ok) {
        if (ticket !== attempt.current) return
        if (response.status === 401) return onSessionEnd()
        setNotice(response.status === 409 ? '另一位用户正在控制' : '申请失败，请稍后重试')
        return
      }
      const { lease_id } = await response.json()
      // The window may lose focus or the socket may close while HTTP is in flight.
      if (ticket !== attempt.current || connection.current !== target || document.hidden) {
        await leaseRequest('DELETE', { lease_id })
        return
      }
      lease.current = { id: lease_id, seq: 0, socket: target.socket }
      setIsControl(true)
      setNotice('已取得控制权，点击画面开始输入')
      send('ping')
    } catch {
      if (ticket === attempt.current) setNotice('无法确认控制权，请稍后重试')
    } finally {
      if (ticket === attempt.current) setPending(false)
    }
  }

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
        if (!lease.current || msg.lease_id !== lease.current.id) return
        if (msg.type === 'pong') setRtt(Math.max(0, Date.now() - msg.sent_at))
        if (msg.type === 'lease_expired' || ['lease_invalid', 'no_lease', 'hid_unavailable'].includes(msg.error)) {
          clear()
          setNotice('控制权已失效，键鼠已释放')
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
  }, [clear])

  useEffect(() => {
    let stopped = false
    let timer: number
    const refresh = async () => {
      try {
        const response = await fetch('/api/v1/status', { signal: AbortSignal.timeout(2500) })
        if (stopped) return
        if (response.status === 401) return onSessionEnd()
        if (!response.ok) throw new Error()
        const current: Status = await response.json()
        if (stopped) return
        if (!current?.video || !current.hid || !current.lease) throw new Error()
        setStatus(current)
        setMode(current.mode)
        setStatusFailed(false)
      } catch {
        if (stopped) return
        // Stale telemetry cannot authorize input. Keep the last known device
        // mode and let the authenticated video stream run independently.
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
  }, [onSessionEnd, relinquish])

  useEffect(() => {
    const visibility = () => { if (document.hidden) relinquish() }
    window.addEventListener('blur', relinquish)
    window.addEventListener('pagehide', relinquish)
    document.addEventListener('visibilitychange', visibility)
    return () => {
      window.removeEventListener('blur', relinquish)
      window.removeEventListener('pagehide', relinquish)
      document.removeEventListener('visibilitychange', visibility)
    }
  }, [relinquish])

  useEffect(() => {
    if (!isControl) return
    const timer = window.setInterval(() => send('ping'), 1000)
    return () => window.clearInterval(timer)
  }, [isControl, send])

  return { status, mode, statusFailed, online, pending, isControl, notice, rtt, send, claim, relinquish }
}
