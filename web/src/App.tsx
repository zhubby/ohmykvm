import { useCallback, useEffect, useRef, useState } from 'react'
import {
  Activity, ArrowRight, Cable, Cast, ChevronRight, Crosshair, Eye, Keyboard, LockKeyhole,
  LogOut, Maximize, Minimize, Monitor, Mouse, MousePointer2, Radio, ShieldCheck, Terminal, UnlockKeyhole,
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
    <span className="brand-name">ohmy<span>kvm</span></span>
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
    <section className="auth-intro" aria-label="ohmykvm 远程控制">
      <Brand />
      <div className="auth-intro-copy">
        <span className="eyebrow"><span className="status-light" /> REMOTE KVM / CONTROL PLANE</span>
        <h1>每一帧，<br />尽在<span>掌控。</span></h1>
        <p>视频、键盘与鼠标，汇聚于一个控制台。<br />连接目标设备，开始你的远程会话。</p>
        <div className="auth-features"><span><Monitor size={16} />实时画面</span><span><Keyboard size={16} />键鼠协同</span><span><ShieldCheck size={16} />权限管理</span></div>
      </div>
      <div className="auth-intro-footer"><span>OHMYKVM</span><span>REMOTE ACCESS / v0.1.0</span></div>
    </section>
    <section className="auth-panel" aria-label="会话认证">
      {credentialsRequired
        ? <AuthForm initialized={authInfo.initialized} onSuccess={openSession}
            onInitialized={() => setAuthInfo({ ...authInfo, initialized: true })} />
        : <Card className="session-card">
            <span className="eyebrow">SESSION / ACCESS</span>
            <h2 role="status">{messages[session]}</h2>
            <p className="session-description">建立会话后即可查看画面和申请键鼠控制权。</p>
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
        <CardDescription>{initialized ? '输入管理员账号和密码以进入控制台。' : '首次启动需要创建管理员账号，没有默认密码。'}</CardDescription>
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
  const { status, mode, statusFailed, online, pending, isControl, notice, rtt, send, claim, relinquish } = useControl(onSessionEnd)
  const [sequence, setSequence] = useState<number | null>(null)
  const [videoError, setVideoError] = useState('')
  const [locked, setLocked] = useState(false)
  const [fullscreen, setFullscreen] = useState(false)
  const [displayError, setDisplayError] = useState('')
  const [administrator, setAdministrator] = useState(false)
  const [settingsOpen, setSettingsOpen] = useState(false)
  const screen = useRef<HTMLElement>(null)
  const frame = useRef<HTMLDivElement>(null)
  const occupied = !isControl && status?.lease.active
  const video = status?.video
  const hardware = mode === 'hardware'
  const simulator = mode === 'simulator'
  const statusMessage = statusFailed ? '设备状态重连中' : '正在获取设备状态'
  const videoAvailable = !video?.state || video.state === 'available'
  const live = videoAvailable && sequence !== null && !settingsOpen

  useEffect(() => {
    const controller = new AbortController()
    void fetch('/api/v1/me', { signal: controller.signal }).then(async response => {
      if (controller.signal.aborted) return
      if (response.status === 401) { onSessionEnd(); return }
      if (response.ok) setAdministrator((await response.json()).role === 'admin')
    }).catch(() => { if (!controller.signal.aborted) setAdministrator(false) })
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

  useEffect(() => {
    if (!live && (isControl || pending)) relinquish()
  }, [live, isControl, pending, relinquish])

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
    <header className="topbar">
      <div className="topbar-inner">
        <Brand />
        <span className="topbar-divider" aria-hidden="true" />
        <span className="topbar-caption">REMOTE KVM</span>
        <Badge className="mode-badge">{hardware ? '设备代理' : simulator ? '本机模拟器' : statusMessage}</Badge>
        <div className={`connection-state ${online ? 'is-online' : ''}`}>
          <span className="status-light" />{online ? '控制通道在线' : '正在连接'}
        </div>
        <div className="topbar-actions">
          {administrator && <Button variant="ghost" onClick={() => {
            relinquish()
            if (document.pointerLockElement) document.exitPointerLock()
            setSettingsOpen(true)
          }}>设置与用户</Button>}
          <Button variant="outline" onClick={logout}><LogOut size={15} />退出会话</Button>
        </div>
      </div>
    </header>
    {settingsOpen ? <AdminSettings onClose={() => setSettingsOpen(false)} onSessionEnd={onSessionEnd} /> : <main className="workspace">
      <div className="workspace-heading">
        <div>
          <p className="eyebrow">WORKSPACE <ChevronRight size={12} /> {hardware ? 'HARDWARE' : simulator ? 'SIMULATOR' : 'CONNECTING'}</p>
          <h1>控制台<span className="title-dot" aria-hidden="true">.</span></h1>
          <p className="workspace-description">{!status ? statusMessage : hardware ? '通过本机设备代理查看画面与控制目标。' : '本机模拟环境，随时准备接入你的设备。'}</p>
        </div>
        <div className="target-status"><Cable size={17} /><div><span className="eyebrow">TARGET DEVICE</span><strong>{!status ? statusMessage : hardware ? '硬件兼容性待验收' : '未连接实机'}</strong></div></div>
      </div>

      <div className="console-grid">
        <section className={`screen ${isControl ? 'has-control' : ''}`} ref={screen} aria-label="视频预览">
          <div className="screen-toolbar">
            <div className="screen-title"><span className="panel-number">01</span><Monitor size={17} /><h2>{hardware ? '采集画面' : simulator ? '模拟画面' : '视频画面'}</h2></div>
            <div className="screen-actions">
              <span className={`view-state ${isControl ? 'is-active' : ''}`}>{isControl ? <MousePointer2 size={13} /> : <Eye size={13} />}{isControl ? '可输入' : '只读'}</span>
              {isControl && <Button variant="outline" size="sm" onClick={toggleLock} title="按 Esc 退出并归还控制权">
                <Crosshair size={14} />{locked ? '退出指针锁' : '锁定指针'}
              </Button>}
              <Button variant="ghost" size="icon" aria-label={fullscreen ? '退出全屏' : '全屏'} onClick={toggleFull}>
                {fullscreen ? <Minimize size={16} /> : <Maximize size={16} />}
              </Button>
            </div>
          </div>
          <div className="video-stage">
            <VideoFrame available={videoAvailable} live={live} ref={frame} isControl={isControl}
              send={send} relinquish={relinquish} onFrame={setSequence} onSessionEnd={onSessionEnd} onError={setVideoError} />
            {!live && <div className="video-connecting" role="status"><Radio size={24} /><span>
              {videoAvailable ? videoError || '正在连接视频流…'
                : video?.state === 'offline' ? '采集代理离线，等待恢复' : '正在等待采集画面…'}
            </span></div>}
          </div>
          <div className="stream-bar">
            <span className={`stream-state ${live ? 'is-live' : ''}`}><span className="status-light" />{live ? 'LIVE' : 'WAITING'}</span>
            <span>{hardware ? 'JPEG' : 'MJPEG'}</span>
            {video && <><span>{video.width} × {video.height}</span><span>{video.fps} FPS <small>设定</small></span></>}
            <span className="stream-sequence">{live ? '#' + String(sequence).padStart(6, '0') : '等待画面'}</span>
          </div>
          {displayError && <p className="display-error" role="alert">{displayError}</p>}
        </section>

        <aside className="control-sidebar">
          <Card className={`control-card ${isControl ? 'has-control' : ''}`}>
            <CardHeader>
              <div className="panel-heading"><span className="eyebrow">02 / INPUT CONTROL</span><MousePointer2 size={16} /></div>
              <CardTitle>键鼠控制</CardTitle>
              <div className={`control-state ${isControl ? 'is-active' : ''}`}>
                <span className="status-light" />{isControl ? '由你控制' : occupied ? '其他会话占用' : '当前为只读模式'}
              </div>
              <CardDescription>{isControl
                ? locked ? '按 Esc 退出指针锁并归还控制权。' : '点击画面发送键鼠输入。切换窗口时自动归还控制权。'
                : occupied ? '仍可观看画面。对方归还控制权后即可接管。' : '申请独占控制权，开始远程键鼠操作。'}</CardDescription>
            </CardHeader>
            <CardContent>
              {isControl
                ? <Button className="claim-button w-full" variant="destructive" size="lg" onClick={relinquish}><UnlockKeyhole size={17} />归还控制权<ArrowRight size={16} /></Button>
                : <Button className="claim-button w-full" size="lg" disabled={!online || !live || !status || occupied || pending} onClick={claim}>
                    <LockKeyhole size={17} />{pending ? '正在申请' : '取得控制权'}<ArrowRight size={16} />
                  </Button>}
              <p className="control-notice" role="status">{statusFailed ? '设备状态重连中，输入已暂停' : notice}</p>
              <div className="control-shortcut">{locked
                ? <><span>退出指针锁并归还控制权</span><kbd>ESC</kbd></>
                : <><span>窗口失焦时自动归还控制权</span><ShieldCheck size={13} /></>}</div>
            </CardContent>
          </Card>
          <Card className="telemetry-card">
            <CardHeader>
              <div className="panel-heading"><span className="eyebrow">03 / TELEMETRY</span><Activity size={16} /></div>
              <CardTitle>{!status ? statusMessage : simulator ? '模拟器状态' : '设备状态'}</CardTitle>
            </CardHeader>
            <CardContent>
              <dl className="telemetry-grid">
                <div><dt><Keyboard size={14} />按下的键</dt><dd>{status?.hid.keys_down ?? '—'}</dd></div>
                <div><dt><Mouse size={14} />鼠标按钮</dt><dd>{status?.hid.buttons_down ?? '—'}</dd></div>
              </dl>
              <dl className="telemetry-rows">
                <div><dt>HID 报告总数</dt><dd>{status?.hid.reports ?? '—'}</dd></div>
                {hardware
                  ? <div><dt>采集帧号</dt><dd>{video?.seq ?? '—'}</dd></div>
                  : <div><dt>视频连接数</dt><dd>{video?.viewers ?? '—'}</dd></div>}
                <div><dt>心跳往返时间</dt><dd>{rtt === null ? '—' : <>{rtt}<small> ms</small></>}</dd></div>
              </dl>
            </CardContent>
          </Card>
          <div className="safety-note"><ShieldCheck size={17} /><p>输入安全保护<span>{status ? `心跳中断 ${status.lease.ttl_ms / 1000} 秒后自动释放键鼠` : '正在读取服务端租约状态'}</span></p></div>
        </aside>
      </div>
      <footer className="workspace-footer">
        <span><Terminal size={14} />{hardware ? '画面和输入通过本机设备代理传输，真实设备兼容性需单独验收。' : simulator ? 'SIMULATOR · 视频由本机生成，键鼠报告仅写入内存。' : '等待设备信息'}</span>
        <span className="footer-version">OHMYKVM / v0.1.0</span>
      </footer>
    </main>}
  </div>
}
