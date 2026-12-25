import { useCallback, useEffect, useRef, useState } from 'react'
import {
  Cast, Crosshair, Keyboard,
  Maximize, Minimize, Monitor, Mouse, PanelRight, Radio, ShieldCheck, X, XCircle,
} from 'lucide-react'
import { version } from '../package.json'
import VideoFrame from './VideoFrame'
import VideoSettings from './VideoSettings'
import { useControl } from './useControl'
import { Badge } from './components/ui/badge'
import { Button } from './components/ui/button'

function Brand() {
  return <div className="brand">
    <span className="brand-mark"><Cast size={22} strokeWidth={2} /></span>
    <span className="brand-name">OhMy<span>KVM</span></span>
  </div>
}

export default function App() {
  // OhMyKVM is intentionally account-free. The API still performs CSRF
  // validation and control-lease arbitration, while the console is available
  // as soon as the page loads.
  const [sessionReady, setSessionReady] = useState(false)
  useEffect(() => {
    let stopped = false
    // Capabilities is a lightweight protected GET and provides the first
    // session cookie before status, video and WebSocket requests fan out.
    void fetch('/api/v1/capabilities', { cache: 'no-store', signal: AbortSignal.timeout(5000) })
      .catch(() => undefined)
      .finally(() => { if (!stopped) setSessionReady(true) })
    return () => { stopped = true }
  }, [])
  if (!sessionReady) return <div className="console-shell" role="status"><div className="video-connecting"><Radio size={24} /><span>正在连接 OhMyKVM…</span></div></div>
  return <Console />
}

function Console() {
  const [sequence, setSequence] = useState<number | null>(null)
  const [videoError, setVideoError] = useState('')
  const [locked, setLocked] = useState(false)
  const [fullscreen, setFullscreen] = useState(false)
  const [displayError, setDisplayError] = useState('')
  // Anonymous access grants the same control capability as the former
  // operator role. Device exclusivity is enforced by the control lease.
  const role: string = 'admin'
  const [drawerOpen, setDrawerOpen] = useState(false)
  const [videoSettingsCloseSignal, setVideoSettingsCloseSignal] = useState(0)
  const [toolsOpen, setToolsOpen] = useState(true)
  // Frame delivery can run faster than the UI needs to repaint. Coalesce
  // sequence labels to one React update per compositor tick so status panels
  // never compete with JPEG decoding or pointer input at higher capture FPS.
  const sequenceFrame = useRef<number | null>(null)
  const sequenceRaf = useRef<number | undefined>(undefined)
  const updateSequence = useCallback((next: number | null) => {
    sequenceFrame.current = next
    if (sequenceRaf.current !== undefined) return
    sequenceRaf.current = window.requestAnimationFrame(() => {
      sequenceRaf.current = undefined
      setSequence(sequenceFrame.current)
    })
  }, [])
  useEffect(() => () => {
    if (sequenceRaf.current !== undefined) window.cancelAnimationFrame(sequenceRaf.current)
  }, [])
  const canControl = role === 'admin' || role === 'operator'
  const toggleDrawer = () => {
    setDrawerOpen(value => !value)
    setVideoSettingsCloseSignal(value => value + 1)
  }
  const toggleTools = () => {
    const next = !toolsOpen
    setToolsOpen(next)
    if (!next) {
      setDrawerOpen(false)
      setVideoSettingsCloseSignal(signal => signal + 1)
    }
  }
  const { status, mode, statusFailed, online, foreground, paused, denied, isControl, notice, rtt, inputLatency, send, pause, resume } =
    useControl(canControl && sequence !== null)
  const screen = useRef<HTMLElement>(null)
  const frame = useRef<HTMLDivElement>(null)
  const video = status?.video
  const hardware = mode === 'hardware'
  const simulator = mode === 'simulator'
  const statusMessage = statusFailed ? '设备状态重连中' : '正在获取设备状态'
  const videoAvailable = !video?.state || video.state === 'available'
  const live = videoAvailable && sequence !== null
  const controlState = isControl ? '由你控制'
    : !role ? '正在检查控制权限'
    : !canControl || denied ? '当前访问无键鼠权限'
    : !foreground || paused || statusFailed ? '输入已暂停'
    : !live ? '等待画面'
    : status?.lease.active ? '其他会话占用' : '正在连接键鼠'
  const controlHint = !role ? '正在读取控制权限'
    : !canControl || denied ? '管理员和操作员可使用键鼠。'
    : !foreground ? '切回窗口后自动连接键鼠。'
    : paused ? '点击画面恢复键鼠连接。'
    : !live ? '收到画面后自动连接键鼠。'
    : !isControl && status?.lease.active ? '对方离开后将自动接管。'
    : locked ? '按 Esc 退出指针锁并暂停输入。'
    : '点击画面即可操作，也可以锁定指针。'
  const toolNotice = statusFailed || !['键鼠已连接', '控制通道已连接', '键鼠已释放'].includes(notice)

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

  return <div className="console-shell">
    <header className="topbar compact-topbar">
      <div className="topbar-inner">
        <Brand />
        <span className="topbar-caption">REMOTE KVM</span>
        <Badge className="mode-badge">{hardware ? '设备代理' : simulator ? '本机模拟器' : statusMessage}</Badge>
        <div className={`connection-state ${online ? 'is-online' : ''}`}>
          <span className="status-light" />{online ? '控制通道在线' : '正在连接'}
        </div>
        <div className="topbar-actions" />
      </div>
    </header>
    <main className="workspace video-first-workspace">
      <h1 className="console-title">控制台<span className="title-dot" aria-hidden="true">.</span></h1>
      <section className={`screen ${isControl ? 'has-control' : ''}`} ref={screen} aria-label="视频预览">
        <div className="video-stage">
          <VideoFrame available={videoAvailable} capture={hardware ? video : undefined} live={live} ref={frame} isControl={isControl}
            send={send} pause={pause} resume={resume} onFrame={updateSequence} onError={setVideoError} />
          {!live && <div className="video-connecting" role="status"><Radio size={24} /><span>
            {videoAvailable ? videoError || '正在连接视频流…'
              : video?.state === 'offline' ? '采集代理离线，等待恢复' : '正在等待采集画面…'}
          </span></div>}
          <div className={`floating-tools ${toolsOpen ? 'is-open' : 'is-collapsed'}`} aria-label="视频工具">
            <Button variant="ghost" size="icon" aria-label={toolsOpen ? '收起工具栏' : '展开工具栏'} title={toolsOpen ? '收起工具栏' : '展开工具栏'} onClick={toggleTools}>
              <PanelRight size={17} />
            </Button>
            {toolsOpen && <div className="tool-summary" aria-label="视频与控制状态">
              <div className="tool-summary-title"><Monitor size={15} /><h2>{hardware ? '采集画面' : simulator ? '模拟画面' : '视频画面'}</h2></div>
              <div className={`tool-summary-control ${isControl ? 'is-active' : ''}`}><span className="status-light" />{controlState}</div>
              <div className="tool-summary-metrics">
                <span className={`stream-state ${live ? 'is-live' : ''}`}><span className="status-light" />{live ? 'LIVE' : 'WAITING'}</span>
                <span>{hardware ? 'JPEG' : 'MJPEG'}</span>
                {video && <><span>{video.width} × {video.height}</span><span>{video.fps} FPS</span></>}
                <span className="stream-sequence">{live ? '#' + String(sequence).padStart(6, '0') : '等待画面'}</span>
              </div>
              {toolNotice && <p className="tool-summary-notice" role="status">{statusFailed ? '设备状态重连中，输入已暂停' : notice}</p>}
              {displayError && <p className="tool-summary-error" role="alert">{displayError}</p>}
              <span className="footer-version">OhMyKVM / v{version}</span>
            </div>}
            {toolsOpen && <div className="tool-actions" aria-label="视频工具操作">
              <VideoSettings closeSignal={videoSettingsCloseSignal} onOpenChange={open => { if (open) setDrawerOpen(false) }} activeMode={video ? { width: video.width, height: video.height, fps: video.fps } : undefined} />
              {isControl && <Button className="tool-item" variant="ghost" size="icon" aria-label={locked ? '退出指针锁' : '锁定指针'} title={locked ? '退出指针锁' : '锁定指针'} onClick={toggleLock}>
                <Crosshair size={17} />
              </Button>}
              {isControl && <Button className="tool-item release-tool" variant="ghost" size="icon" aria-label="释放控制权" title="释放控制权" onClick={pause}>
                <XCircle size={17} />
              </Button>}
              <Button className="tool-item" variant="ghost" size="icon" aria-label={fullscreen ? '退出全屏' : '全屏'} title={fullscreen ? '退出全屏' : '全屏'} onClick={toggleFull}>
                {fullscreen ? <Minimize size={17} /> : <Maximize size={17} />}
              </Button>
              <Button className="tool-item" variant="ghost" size="icon" aria-label="设备状态" title="设备状态" onClick={toggleDrawer}>
                {drawerOpen ? <X size={17} /> : <PanelRight size={17} />}
              </Button>
            </div>}
          </div>
          {drawerOpen && <aside className="device-drawer" aria-label="设备状态">
            <div className="drawer-heading"><div><span className="eyebrow">DEVICE STATUS</span><h2>{simulator ? '模拟器状态' : '设备状态'}</h2></div><Button variant="ghost" size="icon" aria-label="关闭设备状态" onClick={() => setDrawerOpen(false)}><X size={16} /></Button></div>
            <div className={`drawer-control ${isControl ? 'is-active' : ''}`}><span className="status-light" />{controlState}</div>
            <p className="drawer-hint">{controlHint}</p>
            <dl className="telemetry-grid">
              <div><dt><Keyboard size={13} />按下的键</dt><dd>{status?.hid.keys_down ?? '—'}</dd></div>
              <div><dt><Mouse size={13} />鼠标按钮</dt><dd>{status?.hid.buttons_down ?? '—'}</dd></div>
            </dl>
            <dl className="telemetry-rows">
              <div><dt>HID 报告总数</dt><dd>{status?.hid.reports ?? '—'}</dd></div>
              <div><dt>{hardware ? '采集帧号' : '视频连接数'}</dt><dd>{hardware ? video?.seq ?? '—' : video?.viewers ?? '—'}</dd></div>
              <div><dt>心跳往返时间</dt><dd>{rtt === null ? '—' : <>{rtt}<small> ms</small></>}</dd></div>
              <div><dt>输入确认延迟</dt><dd>{inputLatency === null ? '—' : <>{inputLatency.roundTripMs}<small> ms</small></>}</dd></div>
              <div><dt>服务端处理</dt><dd>{inputLatency?.processingUs === null || inputLatency === null ? '—' : <>{inputLatency.processingUs}<small> μs</small></>}</dd></div>
              <div><dt>视频状态</dt><dd>{live ? 'LIVE' : 'WAITING'}</dd></div>
            </dl>
            <p className="drawer-notice" role="status">{statusFailed ? '设备状态重连中，输入已暂停' : notice}</p>
            <div className="control-shortcut">{locked ? <><span>退出指针锁</span><kbd>ESC</kbd></> : <><span>窗口失焦时自动释放键鼠</span><ShieldCheck size={13} /></>}</div>
          </aside>}
        </div>
      </section>
    </main>
  </div>
}
