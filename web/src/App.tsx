import { useCallback, useEffect, useRef, useState } from 'react'
import {
  Activity, ArrowRight, Cable, Cast, Crosshair, Eye, Keyboard, LockKeyhole,
  LogOut, Maximize, Minimize, Monitor, Mouse, MousePointer2, UnlockKeyhole,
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
  return <div className="flex items-center gap-2.5 text-[21px] font-bold tracking-[-0.045em] text-slate-50 max-[620px]:gap-1.5 max-[620px]:text-lg">
    <Cast className="text-amber-300" size={23} strokeWidth={2.5} />ohmykvm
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
  return <main className="flex min-h-svh flex-col items-center justify-center gap-6 px-6 text-center">
    <Brand />
    {credentialsRequired
      ? <AuthForm initialized={authInfo.initialized} onSuccess={openSession}
          onInitialized={() => setAuthInfo({ ...authInfo, initialized: true })} />
      : <>
          <h1 className="text-lg font-medium text-slate-300" role="status">{messages[session]}</h1>
          {session === 'closed' && authInfo?.dev_mode &&
            <Button size="lg" onClick={() => setSession('opening')}>进入模拟器 <ArrowRight /></Button>}
          {session === 'failed' &&
            <Button size="lg" onClick={() => setSession('checking')}>重新连接 <ArrowRight /></Button>}
          {session === 'retry' &&
            <Button size="lg" onClick={() => setSession('closing')}>重试退出</Button>}
        </>}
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
  return <Card className="w-full max-w-[420px]">
    <form className="grid gap-4 p-7 text-left" onSubmit={submit} aria-busy={pending}>
      <CardHeader className="p-0 pb-2">
        <CardTitle className="text-xl">{initialized ? '本机登录' : '初始化管理员'}</CardTitle>
        <CardDescription>{initialized ? '输入管理员账号和密码以进入控制台。' : '首次启动需要创建管理员账号，没有默认密码。'}</CardDescription>
      </CardHeader>
      <Label>账号<Input name="username" autoComplete="username" required maxLength={64}
        pattern={'[A-Za-z0-9_.\\-]+'} title="使用英文字母、数字、下划线、点或短横线"
        value={username} onChange={event => setUsername(event.target.value)} disabled={pending} /></Label>
      <Label>密码<Input name="password" type="password" required
        autoComplete={initialized ? 'current-password' : 'new-password'}
        aria-describedby="password-help" value={password}
        onChange={event => setPassword(event.target.value)} disabled={pending} /></Label>
      <p className="text-xs text-slate-500" id="password-help">密码长度为 12–1024 字节。</p>
      {!initialized && <Label>确认密码<Input name="confirmation" type="password" autoComplete="new-password"
        required value={confirmation} onChange={event => setConfirmation(event.target.value)} disabled={pending} /></Label>}
      {error && <p className="text-sm text-rose-300" role="alert">{error}</p>}
      <Button size="lg" type="submit" disabled={pending}>
        {pending ? '正在处理' : initialized ? '登录' : '创建管理员并登录'}<ArrowRight />
      </Button>
      <p className="text-xs text-slate-500">视频与键鼠来源由服务端设备配置决定。</p>
    </form>
  </Card>
}

function Console({ onSessionEnd, logout }: { onSessionEnd: () => void; logout: () => void }) {
  const { status, online, pending, isControl, notice, rtt, send, claim, relinquish } = useControl(onSessionEnd)
  const [live, setLive] = useState(false)
  const [locked, setLocked] = useState(false)
  const [fullscreen, setFullscreen] = useState(false)
  const [displayError, setDisplayError] = useState('')
  const [administrator, setAdministrator] = useState(false)
  const [settingsOpen, setSettingsOpen] = useState(false)
  const screen = useRef<HTMLElement>(null)
  const frame = useRef<HTMLDivElement>(null)
  const occupied = !isControl && status?.lease.active
  const video = status?.video
  const hardware = status?.mode === "hardware"
  const videoAvailable = !!status && (!video?.state || video.state === "available")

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
    <header className="border-b border-slate-800/90 bg-slate-950/80">
      <div className="mx-auto flex min-h-16 w-[min(1536px,94%)] items-center gap-4 max-[620px]:flex-wrap max-[620px]:gap-2 max-[620px]:py-2">
        <Brand />
        <Badge className="border-amber-400/30 bg-amber-400/10 text-amber-300">{hardware ? "设备代理" : "本机模拟器"}</Badge>
        <span className="flex-1 max-[620px]:basis-full max-[620px]:h-0" />
        <span className="hidden items-center gap-2 text-sm text-slate-300 sm:flex"><i className={`h-2 w-2 rounded-full bg-amber-300 ${online ? 'bg-emerald-300 shadow-[0_0_0_3px_rgba(110,231,183,.12)]' : ''}`} />{online ? '控制通道在线' : '正在连接'}</span>
        {administrator && <Button variant="ghost" onClick={() => {
          relinquish()
          if (document.pointerLockElement) document.exitPointerLock()
          setSettingsOpen(true)
        }}>设置与用户</Button>}
        <Button variant="outline" onClick={logout}><LogOut />退出会话</Button>
      </div>
    </header>
    {settingsOpen ? <AdminSettings onClose={() => setSettingsOpen(false)} onSessionEnd={onSessionEnd} /> : <main className="mx-auto w-[min(1536px,94%)]">
      <div className="my-6 flex items-center gap-4 sm:my-7">
        <h1 className="text-2xl font-semibold tracking-tight text-slate-100">控制台</h1>
        <span className="flex items-center gap-2 text-sm text-slate-400"><Cable size={16} />{hardware ? "硬件兼容性待验收" : "未连接实机"}</span>
      </div>
      <div className="grid items-start gap-5 lg:grid-cols-[minmax(0,1fr)_clamp(296px,24vw,350px)]">
        <section className="overflow-hidden rounded-xl border border-slate-800/90 bg-slate-900/70 shadow-2xl shadow-black/10" ref={screen} aria-label="视频预览">
          <div className="flex min-h-14 items-center gap-2.5 border-b border-slate-800/80 px-4">
            <Monitor className="text-slate-400" size={19} /><h2 className="text-base font-semibold text-slate-100">{hardware ? "采集画面" : "模拟画面"}</h2>
            <span className="flex-1" />
            <span className="hidden items-center gap-1.5 text-sm text-slate-300 sm:flex">{isControl ? <MousePointer2 size={16} /> : <Eye size={16} />}{isControl ? '可输入' : '只读'}</span>
            {isControl && <Button variant="outline" size="sm" onClick={toggleLock} title="按 Esc 退出并归还控制权">
              <Crosshair size={16} />{locked ? '退出指针锁' : '锁定指针'}
            </Button>}
            <Button variant="ghost" size="icon" aria-label={fullscreen ? '退出全屏' : '全屏'} onClick={toggleFull}>
              {fullscreen ? <Minimize size={17} /> : <Maximize size={17} />}
            </Button>
          </div>
          <div className="relative bg-slate-950">
            <VideoFrame available={videoAvailable} ref={frame} isControl={isControl} send={send} relinquish={relinquish} onVideoState={setLive} />
            {!live && <div className="absolute inset-0 grid place-content-center text-sm text-slate-400">正在连接视频流…</div>}
          </div>
          <div className="flex min-h-11 items-center gap-4 border-t border-slate-800/80 px-4 font-mono text-xs text-slate-400">
            <span className="flex items-center gap-2"><i className={`h-2 w-2 rounded-full bg-amber-300 ${live ? 'bg-emerald-300' : ''}`} /> MJPEG</span>
            {video && <><span>{video.width} × {video.height}</span><span>设定 {video.fps} FPS</span></>}
            <span className="flex-1" />
            <span>{live && video ? '#' + String(video.seq).padStart(6, '0') : '等待画面'}</span>
          </div>
          {displayError && <p className="px-4 pb-3 text-sm text-amber-300" role="alert">{displayError}</p>}
        </section>

        <aside className="grid gap-4">
          <Card>
            <CardHeader>
              <div className="flex items-center justify-between gap-3"><CardTitle>键鼠控制</CardTitle><span className={isControl ? 'text-sm text-emerald-300' : 'text-sm text-slate-400'}>{isControl ? '由你控制' : occupied ? '其他会话占用' : '只读'}</span></div>
              <CardDescription>{isControl
                ? locked ? '按 Esc 退出指针锁并归还控制权。' : '点击画面发送键鼠输入。切换窗口时自动归还控制权。'
                : occupied ? '仍可观看画面。对方归还控制权后即可接管。' : '取得控制权后，点击画面即可发送键鼠输入。'}</CardDescription>
            </CardHeader>
            <CardContent>
              {isControl
                ? <Button className="w-full" variant="destructive" size="lg" onClick={relinquish}><UnlockKeyhole />归还控制权</Button>
                : <Button className="w-full" size="lg" disabled={!online || !live || !status || occupied || pending} onClick={claim}>
                    <LockKeyhole />{pending ? '正在申请' : '取得控制权'}
                  </Button>}
              <div className="mt-3 text-xs text-slate-400" role="status">{notice}</div>
            </CardContent>
          </Card>
          <Card>
            <CardHeader><div className="flex items-center justify-between"><CardTitle>{hardware ? "设备状态" : "模拟器状态"}</CardTitle><Activity className="text-slate-400" size={18} /></div></CardHeader>
            <CardContent>
              <dl className="divide-y divide-slate-800/80">
                <div className="flex min-h-11 items-center justify-between gap-3"><dt className="flex items-center gap-2 text-sm text-slate-300"><Keyboard size={16} />按下的键</dt><dd className="font-mono text-sm text-slate-100">{status?.hid.keys_down ?? '—'}</dd></div>
                <div className="flex min-h-11 items-center justify-between gap-3"><dt className="flex items-center gap-2 text-sm text-slate-300"><Mouse size={16} />按下的鼠标按钮</dt><dd className="font-mono text-sm text-slate-100">{status?.hid.buttons_down ?? '—'}</dd></div>
                <div className="flex min-h-11 items-center justify-between gap-3"><dt className="text-sm text-slate-300">HID 报告总数</dt><dd className="font-mono text-sm text-slate-100">{status?.hid.reports ?? '—'}</dd></div>
                <div className="flex min-h-11 items-center justify-between gap-3"><dt className="text-sm text-slate-300">视频连接数</dt><dd className="font-mono text-sm text-slate-100">{video?.viewers ?? '—'}</dd></div>
                <div className="flex min-h-11 items-center justify-between gap-3"><dt className="text-sm text-slate-300">心跳往返时间</dt><dd className="font-mono text-sm text-slate-100">{rtt === null ? '—' : rtt + ' ms'}</dd></div>
              </dl>
            </CardContent>
          </Card>
        </aside>
      </div>
      <footer className="py-5 pb-8 text-sm text-slate-500">{hardware ? "画面和输入通过本机设备代理传输，真实设备兼容性需单独验收。" : "视频由本机生成，键鼠报告仅写入内存。"}{status && '心跳中断 ' + status.lease.ttl_ms / 1000 + ' 秒后自动释放键鼠。'}</footer>
    </main>}
  </>
}
