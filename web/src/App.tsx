import { useCallback, useEffect, useRef, useState } from 'react'
import {
  Activity, ArrowRight, Cable, Cast, Crosshair, Eye, Keyboard, LockKeyhole,
  LogOut, Maximize, Minimize, Monitor, Mouse, MousePointer2, UnlockKeyhole,
} from 'lucide-react'
import VideoFrame from './VideoFrame'
import { useControl } from './useControl'

const signedOut = 'ohmykvm.sim.signedOut'

function csrfToken() {
  return document.cookie.split('; ').find(value => value.startsWith('ohmykvm_csrf='))?.slice('ohmykvm_csrf='.length)
}

function Brand() {
  return <div className="brand"><Cast size={23} strokeWidth={2.5} />ohmykvm</div>
}

export default function App() {
  const [session, setSession] = useState<'opening' | 'open' | 'closed' | 'closing' | 'failed' | 'retry'>(
    () => localStorage.getItem(signedOut) ? 'closed' : 'opening',
  )
  const endSession = useCallback(() => {
    localStorage.setItem(signedOut, '1')
    setSession('closed')
  }, [])

  useEffect(() => {
    if (session !== 'opening' && session !== 'closing') return
    const login = session === 'opening'
    let stopped = false
    const run = async () => {
      if (stopped) return
      try {
        const response = await fetch('/api/v1/auth/' + (login ? 'login' : 'logout'), {
          method: 'POST', headers: { 'Content-Type': 'application/json', ...(login ? {} : { 'X-CSRF-Token': csrfToken() ?? '' }) }, body: '{}', signal: AbortSignal.timeout(5000),
        })
        if (stopped) return
        if (!response.ok && (login || response.status !== 401)) throw new Error()
        if (login) {
          localStorage.removeItem(signedOut)
          setSession('open')
        } else {
          endSession()
        }
      } catch {
        if (!stopped) setSession(login ? 'failed' : 'retry')
      }
    }
    // React StrictMode may dispose the first effect before the request starts.
    queueMicrotask(run)
    return () => { stopped = true }
  }, [session, endSession])

  useEffect(() => {
    const sync = (event: StorageEvent) => {
      if (event.key === signedOut && event.newValue) setSession('closed')
    }
    window.addEventListener('storage', sync)
    return () => window.removeEventListener('storage', sync)
  }, [])

  if (session === 'open') {
    return <Console onSessionEnd={endSession} logout={() => setSession('closing')} />
  }
  const messages = {
    opening: '正在连接本机模拟器',
    closing: '正在退出会话',
    closed: '会话已结束',
    failed: '无法连接模拟器，请检查本机服务',
    retry: '本页已停止输入，服务端尚未确认退出',
  }
  return <main className="welcome">
    <Brand />
    <h1 role="status">{messages[session]}</h1>
    {(session === 'closed' || session === 'failed') &&
      <button className="primary" onClick={() => setSession('opening')}>进入模拟器 <ArrowRight /></button>}
    {session === 'retry' &&
      <button className="primary" onClick={() => setSession('closing')}>重试退出</button>}
  </main>
}

function Console({ onSessionEnd, logout }: { onSessionEnd: () => void; logout: () => void }) {
  const { status, online, pending, isControl, notice, rtt, send, claim, relinquish } = useControl(onSessionEnd)
  const [live, setLive] = useState(false)
  const [locked, setLocked] = useState(false)
  const [fullscreen, setFullscreen] = useState(false)
  const [displayError, setDisplayError] = useState('')
  const screen = useRef<HTMLElement>(null)
  const frame = useRef<HTMLDivElement>(null)
  const occupied = !isControl && status?.lease.active
  const video = status?.video

  useEffect(() => {
    const lock = () => setLocked(document.pointerLockElement === frame.current)
    const full = () => setFullscreen(document.fullscreenElement === screen.current)
    document.addEventListener('pointerlockchange', lock)
    document.addEventListener('fullscreenchange', full)
    return () => {
      document.removeEventListener('pointerlockchange', lock)
      document.removeEventListener('fullscreenchange', full)
    }
  }, [])

  useEffect(() => {
    if (!live && isControl) relinquish()
  }, [live, isControl, relinquish])

  const toggleLock = async () => {
    setDisplayError('')
    try {
      if (locked) document.exitPointerLock()
      else {
        frame.current?.focus()
        await frame.current?.requestPointerLock()
      }
    } catch {
      setDisplayError('无法锁定指针，可直接点击画面操作')
    }
  }

  const toggleFull = async () => {
    setDisplayError('')
    try {
      if (fullscreen) await document.exitFullscreen()
      else await screen.current?.requestFullscreen()
    } catch {
      setDisplayError('浏览器未允许全屏')
    }
  }

  return <>
    <header>
      <div className="bar">
        <Brand />
        <span className="tag">本机模拟器</span>
        <span className="grow" />
        <span className="connection"><i className={online ? 'ok' : ''} />{online ? '控制通道在线' : '正在连接'}</span>
        <button onClick={logout}><LogOut />退出会话</button>
      </div>
    </header>
    <main className="workspace">
      <div className="heading">
        <h1>控制台</h1>
        <span><Cable />未连接实机</span>
      </div>
      <div className="layout">
        <section className="screen panel" ref={screen} aria-label="视频预览">
          <div className="toolbar">
            <Monitor /><h2>模拟画面</h2>
            <span className="grow" />
            <span className="mode">{isControl ? <MousePointer2 /> : <Eye />}{isControl ? '可输入' : '只读'}</span>
            {isControl && <button onClick={toggleLock} title="按 Esc 退出并归还控制权">
              <Crosshair />{locked ? '退出指针锁' : '锁定指针'}
            </button>}
            <button aria-label={fullscreen ? '退出全屏' : '全屏'} onClick={toggleFull}>
              {fullscreen ? <Minimize /> : <Maximize />}
            </button>
          </div>
          <div className="picture">
            <VideoFrame ref={frame} isControl={isControl} send={send} relinquish={relinquish} onVideoState={setLive} />
            {!live && <div className="waiting">正在连接视频流…</div>}
          </div>
          <div className="strip">
            <span><i className={live ? 'ok' : ''} /> MJPEG</span>
            {video && <><span>{video.width} × {video.height}</span><span>设定 {video.fps} FPS</span></>}
            <span className="grow" />
            <span>{live && video ? '#' + String(video.seq).padStart(6, '0') : '等待画面'}</span>
          </div>
          {displayError && <p role="alert">{displayError}</p>}
        </section>

        <aside>
          <section className="panel controls">
            <div className="section-title">
              <h2>键鼠控制</h2>
              <span className={isControl ? 'active' : ''}>{isControl ? '由你控制' : occupied ? '其他会话占用' : '只读'}</span>
            </div>
            <p>{isControl
              ? locked ? '按 Esc 退出指针锁并归还控制权。' : '点击画面发送键鼠输入。切换窗口时自动归还控制权。'
              : occupied ? '仍可观看画面。对方归还控制权后即可接管。' : '取得控制权后，点击画面即可操作模拟键盘和鼠标。'}</p>
            {isControl
              ? <button className="primary release" onClick={relinquish}><UnlockKeyhole />归还控制权</button>
              : <button className="primary" disabled={!online || !live || !status || occupied || pending} onClick={claim}>
                  <LockKeyhole />{pending ? '正在申请' : '取得控制权'}
                </button>}
            <div role="status">{notice}</div>
          </section>
          <section className="panel telemetry">
            <div className="section-title"><h2>模拟器状态</h2><Activity /></div>
            <dl>
              <div><dt><Keyboard />按下的键</dt><dd>{status?.hid.keys_down ?? '—'}</dd></div>
              <div><dt><Mouse />按下的鼠标按钮</dt><dd>{status?.hid.buttons_down ?? '—'}</dd></div>
              <div><dt>HID 报告总数</dt><dd>{status?.hid.reports ?? '—'}</dd></div>
              <div><dt>视频连接数</dt><dd>{video?.viewers ?? '—'}</dd></div>
              <div><dt>心跳往返时间</dt><dd>{rtt === null ? '—' : rtt + ' ms'}</dd></div>
            </dl>
          </section>
        </aside>
      </div>
      <footer>视频由本机生成，键鼠报告仅写入内存。{status && '心跳中断 ' + status.lease.ttl_ms / 1000 + ' 秒后自动释放键鼠。'}</footer>
    </main>
  </>
}
