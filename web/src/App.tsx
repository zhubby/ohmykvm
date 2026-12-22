import { useCallback, useEffect, useRef, useState } from 'react'
import {
  ArrowRight, Cast, Crosshair, Keyboard,
  LogOut, Maximize, Minimize, Monitor, Mouse, PanelRight, Radio, Settings2, ShieldCheck, X, XCircle,
} from 'lucide-react'
import VideoFrame from './VideoFrame'
import AdminSettings from './AdminSettings'
import { useControl } from './useControl'
import { Badge } from './components/ui/badge'
import { Button } from './components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from './components/ui/card'
import { Input } from './components/ui/input'
import { Label } from './components/ui/label'

const signedOut = 'ohmykvm.sim.signedOut'

function csrfToken() {
  return document.cookie.split('; ').find(value => value.startsWith('ohmykvm_csrf='))?.slice('ohmykvm_csrf='.length)
}

function Brand() {
  return <div className="brand">
    <span className="brand-mark"><Cast size={22} strokeWidth={2} /></span>
    <span className="brand-name">OhMy<span>KVM</span></span>
  </div>
}

type AuthInfo = { dev_mode: boolean; initialized: boolean }
type SessionState = 'checking' | 'opening' | 'open' | 'closed' | 'closing' | 'failed' | 'retry'

export default function App() {
  const [session, setSession] = useState<SessionState>('checking')
  const [authInfo, setAuthInfo] = useState<AuthInfo | null>(null)
  const endSession = useCallback(() => {
    localStorage.setItem(signedOut, '1')
    setSession('closed')
  }, [])
  const openSession = useCallback(() => {
    localStorage.removeItem(signedOut)
    setSession('open')
  }, [])

  useEffect(() => {
    if (session !== 'checking' && session !== 'opening' && session !== 'closing') return
    let stopped = false
    const controller = new AbortController()
    const request = (url: string, options: RequestInit = {}) => fetch(url, {
      ...options, signal: AbortSignal.any([controller.signal, AbortSignal.timeout(5000)]),
    })
    const run = async () => {
      if (stopped) return
      try {
        if (session === 'closing') {
          const response = await request('/api/v1/auth/logout', {
            method: 'POST', headers: { 'X-CSRF-Token': csrfToken() ?? '' },
          })
          if (!response.ok && response.status !== 401) throw new Error()
          if (!stopped) endSession()
          return
        }
        const status = await request('/api/v1/auth/status')
        if (!status.ok) throw new Error()
        const info: AuthInfo = await status.json()
        if (stopped) return
        setAuthInfo(info)
        const current = await request('/api/v1/me')
        if (current.ok) {
          if (!stopped) openSession()
          return
        }
        if (current.status !== 401) throw new Error()
        if (!info.dev_mode || (session === 'checking' && localStorage.getItem(signedOut))) {
          if (!stopped) setSession('closed')
          return
        }
        const response = await request('/api/v1/auth/login', {
          method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}',
        })
        if (!response.ok) throw new Error()
        if (!stopped) openSession()
      } catch {
        if (!stopped) setSession(session === 'closing' ? 'retry' : 'failed')
      }
    }
    // React StrictMode may dispose the first effect before the request starts.
    queueMicrotask(run)
    return () => { stopped = true; controller.abort() }
  }, [session, endSession, openSession])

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
    checking: '正在检查本机会话',
    opening: '正在连接本机模拟器',
    closing: '正在退出会话',
    closed: '会话已结束',
    failed: '无法连接服务，请检查本机服务',
    retry: '本页已停止输入，服务端尚未确认退出',
  }
  const credentialsRequired = session === 'closed' && authInfo && !authInfo.dev_mode
  return <main className="auth-shell">
    <section className="auth-intro" aria-label="OhMyKVM 远程控制">
      <Brand />
      <div className="auth-intro-copy">
        <span className="eyebrow"><span className="status-light" /> REMOTE KVM / CONTROL PLANE</span>
        <h1>每一帧，<br />尽在<span>掌控。</span></h1>
        <p>视频、键盘与鼠标，汇聚于一个控制台。<br />连接目标设备，开始你的远程会话。</p>
        <div className="auth-features"><span><Monitor size={16} />实时画面</span><span><Keyboard size={16} />键鼠协同</span><span><ShieldCheck size={16} />权限管理</span></div>
      </div>
      <div className="auth-intro-footer"><span>OhMyKVM</span><span>REMOTE ACCESS / v0.1.0</span></div>
    </section>
    <section className="auth-panel" aria-label="会话认证">
      {credentialsRequired
        ? <AuthForm initialized={authInfo.initialized} onSuccess={openSession}
            onInitialized={() => setAuthInfo({ ...authInfo, initialized: true })} />
        : <Card className="session-card">
            <span className="eyebrow">SESSION / ACCESS</span>
            <h2 role="status">{messages[session]}</h2>
            <p className="session-description">登录后将根据账号权限自动连接键鼠。</p>
            {session === 'closed' && authInfo?.dev_mode &&
              <Button size="lg" onClick={() => setSession('opening')}>进入模拟器 <ArrowRight /></Button>}
            {session === 'failed' &&
              <Button size="lg" onClick={() => setSession('checking')}>重新连接 <ArrowRight /></Button>}
            {session === 'retry' &&
              <Button size="lg" onClick={() => setSession('closing')}>重试退出</Button>}
          </Card>}
      <p className="auth-panel-note"><ShieldCheck size={14} />{authInfo?.dev_mode ? '开发模式 · 仅限本机回环访问' : '账号认证 · 会话权限控制'}</p>
    </section>
  </main>
}

function AuthForm({ initialized, onSuccess, onInitialized }: {
  initialized: boolean; onSuccess: () => void; onInitialized: () => void
}) {
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [confirmation, setConfirmation] = useState('')
  const [pending, setPending] = useState(false)
  const [error, setError] = useState('')
  const request = useRef<AbortController | null>(null)
  useEffect(() => () => request.current?.abort(), [])

  const submit = async (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    if (pending) return
    setError('')
    const passwordBytes = new TextEncoder().encode(password).length
    if (passwordBytes < 12 || passwordBytes > 1024) {
      setError('密码长度须为 12–1024 字节')
      return
    }
    if (!initialized && password !== confirmation) {
      setError('两次输入的密码不一致')
      return
    }
    setPending(true)
    const controller = new AbortController()
    request.current = controller
    const authenticate = (action: string) => fetch('/api/v1/auth/' + action, {
      method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ username, password }),
      signal: AbortSignal.any([controller.signal, AbortSignal.timeout(10000)]),
    })
    try {
      if (!initialized) {
        const response = await authenticate('setup')
        if (response.status === 409) {
          onInitialized()
          setError('管理员已初始化，请使用已有账号登录')
          return
        }
        if (response.status === 429) throw new Error('请求过于频繁，请稍后重试')
        if (!response.ok) throw new Error('初始化失败，请检查账号格式后重试')
        onInitialized()
      }
      const response = await authenticate('login')
      if (response.status === 401) throw new Error('账号或密码错误')
      if (response.status === 429) throw new Error('请求过于频繁，请稍后重试')
      if (!response.ok) throw new Error('登录失败，请稍后重试')
      if (!controller.signal.aborted) onSuccess()
    } catch (failure) {
      if (!controller.signal.aborted) {
        setError(failure instanceof Error && failure.name === 'Error' ? failure.message : '无法连接服务，请稍后重试')
      }
    } finally {
      setPassword('')
      setConfirmation('')
      setPending(false)
    }
  }
  return <Card className="auth-form-card w-full max-w-[440px]">
    <form className="grid gap-4 p-7 text-left" onSubmit={submit} aria-busy={pending}>
      <CardHeader className="p-0 pb-2">
        <span className="eyebrow">SECURE ACCESS / {initialized ? 'SIGN IN' : 'SETUP'}</span>
        <CardTitle className="text-2xl">{initialized ? '本机登录' : '初始化管理员'}</CardTitle>
        <CardDescription>{initialized ? '输入账号和密码以进入控制台。' : '首次启动需要创建管理员账号，没有默认密码。'}</CardDescription>
      </CardHeader>
      <Label>账号<Input name="username" autoComplete="username" required maxLength={64}
        pattern={'[A-Za-z0-9_.\\-]+'} title="使用英文字母、数字、下划线、点或短横线"
        value={username} onChange={event => setUsername(event.target.value)} disabled={pending} /></Label>
      <Label>密码<Input name="password" type="password" required
        autoComplete={initialized ? 'current-password' : 'new-password'}
        aria-describedby="password-help" value={password}
        onChange={event => setPassword(event.target.value)} disabled={pending} /></Label>
      <p className="text-xs text-slate-400" id="password-help">密码长度为 12–1024 字节。</p>
      {!initialized && <Label>确认密码<Input name="confirmation" type="password" autoComplete="new-password"
        required value={confirmation} onChange={event => setConfirmation(event.target.value)} disabled={pending} /></Label>}
      {error && <p className="text-sm text-rose-300" role="alert">{error}</p>}
      <Button size="lg" type="submit" disabled={pending}>
        {pending ? '正在处理' : initialized ? '登录' : '创建管理员并登录'}<ArrowRight />
      </Button>
      <p className="text-xs text-slate-400">视频与键鼠来源由服务端设备配置决定。</p>
    </form>
  </Card>
}

function Console({ onSessionEnd, logout }: { onSessionEnd: () => void; logout: () => void }) {
  const [sequence, setSequence] = useState<number | null>(null)
  const [videoError, setVideoError] = useState('')
  const [locked, setLocked] = useState(false)
  const [fullscreen, setFullscreen] = useState(false)
  const [displayError, setDisplayError] = useState('')
  const [role, setRole] = useState<string>()
  const [settingsOpen, setSettingsOpen] = useState(false)
  const [drawerOpen, setDrawerOpen] = useState(false)
  const canControl = role === 'admin' || role === 'operator'
  const { status, mode, statusFailed, online, foreground, paused, denied, isControl, notice, rtt, send, pause, resume, relinquish } =
    useControl(onSessionEnd, canControl && sequence !== null && !settingsOpen)
  const screen = useRef<HTMLElement>(null)
  const frame = useRef<HTMLDivElement>(null)
  const video = status?.video
  const hardware = mode === 'hardware'
  const simulator = mode === 'simulator'
  const statusMessage = statusFailed ? '设备状态重连中' : '正在获取设备状态'
  const videoAvailable = !video?.state || video.state === 'available'
  const live = videoAvailable && sequence !== null && !settingsOpen
  const controlState = isControl ? '由你控制'
    : !role ? '正在检查权限'
    : !canControl || denied ? '此账号无键鼠权限'
    : !foreground || paused || statusFailed ? '输入已暂停'
    : !live ? '等待画面'
    : status?.lease.active ? '其他会话占用' : '正在连接键鼠'
  const controlHint = !role ? '正在读取账号信息'
    : !canControl || denied ? '管理员和操作员可使用键鼠。'
    : !foreground ? '切回窗口后自动连接键鼠。'
    : paused ? '点击画面恢复键鼠连接。'
    : !live ? '收到画面后自动连接键鼠。'
    : !isControl && status?.lease.active ? '对方离开后将自动接管。'
    : locked ? '按 Esc 退出指针锁并暂停输入。'
    : '点击画面即可操作，也可以锁定指针。'

  useEffect(() => {
    const controller = new AbortController()
    void fetch('/api/v1/me', { signal: controller.signal }).then(async response => {
      if (controller.signal.aborted) return
      if (response.status === 401) { onSessionEnd(); return }
      setRole(response.ok ? (await response.json()).role || 'unknown' : 'unknown')
    }).catch(() => { if (!controller.signal.aborted) setRole('unknown') })
    return () => controller.abort()
  }, [onSessionEnd])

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
        <div className="topbar-actions">
          <Button variant="outline" onClick={logout}><LogOut size={15} />退出会话</Button>
        </div>
      </div>
    </header>
    {settingsOpen ? <AdminSettings activeFps={video?.fps} onClose={() => setSettingsOpen(false)} onSessionEnd={onSessionEnd} /> : <main className="workspace video-first-workspace">
      <h1 className="console-title">控制台<span className="title-dot" aria-hidden="true">.</span></h1>
      <section className={`screen ${isControl ? 'has-control' : ''}`} ref={screen} aria-label="视频预览">
        <div className="video-stage">
          <VideoFrame available={videoAvailable} live={live} ref={frame} isControl={isControl}
            send={send} pause={pause} resume={resume} onFrame={setSequence} onSessionEnd={onSessionEnd} onError={setVideoError} />
          {!live && <div className="video-connecting" role="status"><Radio size={24} /><span>
            {videoAvailable ? videoError || '正在连接视频流…'
              : video?.state === 'offline' ? '采集代理离线，等待恢复' : '正在等待采集画面…'}
          </span></div>}
          <div className="video-overlay-top">
            <div className="overlay-title"><Monitor size={15} /><h2>{hardware ? '采集画面' : simulator ? '模拟画面' : '视频画面'}</h2></div>
            <div className={`overlay-control ${isControl ? 'is-active' : ''}`}><span className="status-light" />{controlState}</div>
          </div>
          <div className="floating-tools" aria-label="视频工具">
            {isControl && <Button variant="ghost" size="icon" aria-label={locked ? '退出指针锁' : '锁定指针'} title={locked ? '退出指针锁' : '锁定指针'} onClick={toggleLock}>
              <Crosshair size={17} />
            </Button>}
            {isControl && <Button variant="ghost" size="icon" className="release-tool" aria-label="释放控制权" title="释放控制权" onClick={pause}>
              <XCircle size={17} />
            </Button>}
            <Button variant="ghost" size="icon" aria-label={fullscreen ? '退出全屏' : '全屏'} title={fullscreen ? '退出全屏' : '全屏'} onClick={toggleFull}>
              {fullscreen ? <Minimize size={17} /> : <Maximize size={17} />}
            </Button>
            <Button variant="ghost" size="icon" aria-label="设备状态" title="设备状态" onClick={() => setDrawerOpen(value => !value)}>
              {drawerOpen ? <X size={17} /> : <PanelRight size={17} />}
            </Button>
            {role === 'admin' && <Button variant="ghost" size="icon" aria-label="设置与用户" title="设置与用户" onClick={() => {
              relinquish()
              if (document.pointerLockElement) document.exitPointerLock()
              setSettingsOpen(true)
            }}><Settings2 size={17} /></Button>}
          </div>
          <div className="stream-hud">
            <span className={`stream-state ${live ? 'is-live' : ''}`}><span className="status-light" />{live ? 'LIVE' : 'WAITING'}</span>
            <span>{hardware ? 'JPEG' : 'MJPEG'}</span>
            {video && <><span>{video.width} × {video.height}</span><span>{video.fps} FPS</span></>}
            <span className="stream-sequence">{live ? '#' + String(sequence).padStart(6, '0') : '等待画面'}</span>
          </div>
          <p className="control-notice-floating" role="status">{statusFailed ? '设备状态重连中，输入已暂停' : notice}</p>
          {displayError && <p className="display-error" role="alert">{displayError}</p>}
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
              <div><dt>视频状态</dt><dd>{live ? 'LIVE' : 'WAITING'}</dd></div>
            </dl>
            <p className="drawer-notice" role="status">{statusFailed ? '设备状态重连中，输入已暂停' : notice}</p>
            <div className="control-shortcut">{locked ? <><span>退出指针锁</span><kbd>ESC</kbd></> : <><span>窗口失焦时自动释放键鼠</span><ShieldCheck size={13} /></>}</div>
          </aside>}
        </div>
      </section>
      <span className="footer-version video-footer-version">OhMyKVM / v0.1.0</span>
    </main>}
  </div>
}
