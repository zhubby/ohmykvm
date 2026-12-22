import { useCallback, useEffect, useRef, useState } from 'react'
import { ArrowLeft, Check, ChevronRight, CircleAlert, Save, Settings2, ShieldCheck } from 'lucide-react'
import { Button } from './components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from './components/ui/card'
import { Input } from './components/ui/input'
import { Label } from './components/ui/label'
import { Select } from './components/ui/select'

type Configuration = {
  schema_version: number; revision: number; session_lifetime_seconds: number
  video_write_timeout_seconds: number; audit_retention_events: number
  max_video_viewers: number; max_control_connections: number
  video_mode: { pixel_format: string; width: number; height: number; fps: number }
}
type ConfigurationResponse = { configuration: Configuration; active_revision?: number; restart_required: boolean }
type VideoMode = Configuration['video_mode']
type CapabilitiesResponse = { video?: { state?: string; value?: { modes?: VideoMode[] } } }
const fields = [
  ['session_lifetime_seconds', '会话有效期（秒）', 300, 28800],
  ['video_write_timeout_seconds', '视频写入超时（秒）', 1, 30],
  ['audit_retention_events', '保留审计事件数', 100, 100000],
  ['max_video_viewers', '最大视频连接数', 1, 8],
  ['max_control_connections', '最大控制连接数', 1, 16],
] as const
type Setting = typeof fields[number][0]
type Draft = Record<Setting, string>
class ApiError extends Error {
  constructor(readonly status: number) { super('请求失败') }
}

function csrfToken() {
  return document.cookie.split('; ').find(value => value.startsWith('ohmykvm_csrf='))?.slice('ohmykvm_csrf='.length) ?? ''
}

export default function AdminSettings({ activeFps, onClose }: {
  activeFps?: number; onClose: () => void
}) {
  const [configuration, setConfiguration] = useState<Configuration | null>(null)
  const [videoModes, setVideoModes] = useState<VideoMode[]>([])
  const [draft, setDraft] = useState<Draft | null>(null)
  const [restart, setRestart] = useState(false)
  const [activeRevision, setActiveRevision] = useState<number | undefined>()
  const [configNotice, setConfigNotice] = useState('')
  const [configError, setConfigError] = useState('')
  const [pending, setPending] = useState(false)
  const requests = useRef(new Set<AbortController>())
  const heading = useRef<HTMLHeadingElement>(null)

  const request = useCallback(async (path: string, options: RequestInit = {}) => {
    const controller = new AbortController()
    requests.current.add(controller)
    try {
      const response = await fetch('/api/v1/' + path, {
        ...options,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken(), ...options.headers },
        signal: AbortSignal.any([controller.signal, AbortSignal.timeout(10000)]),
      })
      if (!response.ok) throw new ApiError(response.status)
      return response
    } finally {
      requests.current.delete(controller)
    }
  }, [])

  const acceptConfiguration = useCallback((result: ConfigurationResponse) => {
    setConfiguration(result.configuration)
    setDraft(Object.fromEntries(fields.map(([field]) => [field, String(result.configuration[field])])) as Draft)
    setRestart(result.restart_required)
    if (result.active_revision !== undefined) setActiveRevision(result.active_revision)
  }, [])

  useEffect(() => {
    let stopped = false
    heading.current?.focus()
    void request('configuration').then(response => response.json()).then(result => {
      if (!stopped) acceptConfiguration(result)
    }).catch(() => { if (!stopped) setConfigError('无法读取设置，请关闭后重试') })
    // Capability discovery is optional for older servers. A missing endpoint
    // Capability discovery is optional while the settings page is loading.
    void request('capabilities').then(response => response.json()).then((result: CapabilitiesResponse) => {
      if (!stopped) setVideoModes(result.video?.value?.modes ?? [])
    }).catch(() => { /* Capability discovery is optional on old servers. */ })
    const current = requests.current
    return () => { stopped = true; current.forEach(controller => controller.abort()) }
  }, [request, acceptConfiguration])

  const save = async (event: React.FormEvent) => {
    event.preventDefault()
    if (!configuration || !draft || pending) return
    setConfigError('')
    setConfigNotice('')
    for (const [field, label, minimum, maximum] of fields) {
      const value = Number(draft[field])
      if (!draft[field].trim() || !Number.isSafeInteger(value) || value < minimum || value > maximum) {
        setConfigError(`${label}须为 ${minimum}–${maximum} 的整数`)
        return
      }
    }
    setPending(true)
    try {
      const body = { ...configuration, ...Object.fromEntries(fields.map(([field]) => [field, Number(draft[field])])) }
      const response = await request('configuration', { method: 'PUT', body: JSON.stringify(body) })
      acceptConfiguration(await response.json())
      setConfigNotice('设置已保存，重启服务后生效')
    } catch (failure) {
      if (failure instanceof ApiError && failure.status === 409) {
        try {
          const response = await request('configuration')
          acceptConfiguration(await response.json())
          setConfigError('设置已被其他会话修改，已载入最新版本。请检查后重新保存')
        } catch { setConfigError('设置发生冲突，无法载入最新版本，请关闭后重试') }
      } else setConfigError('保存失败，请检查输入或稍后重试')
    } finally { setPending(false) }
  }

  return <main className="admin-page mx-auto w-[min(1280px,94%)] pb-10">
    <div className="mb-6 mt-7 flex flex-wrap items-end justify-between gap-5 border-b border-[#354852] pb-6 sm:mt-10">
      <div>
        <p className="mb-3 flex items-center gap-2 font-mono text-[10px] font-medium tracking-[0.2em] text-[#57f3e7]"><Settings2 size={13} aria-hidden="true" />SYSTEM ADMINISTRATION</p>
        <h1 className="text-2xl font-semibold tracking-tight text-[#f5f9fb] sm:text-3xl" ref={heading} tabIndex={-1}>设备设置</h1>
        <p className="mt-3 flex items-start gap-2 text-sm leading-6 text-[#a8bdc8]"><ShieldCheck size={15} className="mt-1 text-[#57f3e7]" aria-hidden="true" />管理期间已停止键鼠输入并归还控制权。</p>
      </div>
      <Button variant="outline" onClick={onClose}><ArrowLeft size={15} aria-hidden="true" />返回控制台</Button>
    </div>

    <div className="grid items-start gap-5">
      <Card aria-labelledby="configuration-heading">
        <CardHeader>
          <p className="flex items-center gap-2 font-mono text-[10px] tracking-[0.16em] text-[#8ea7b4]"><span className="text-[#57f3e7]">01</span><ChevronRight size={11} aria-hidden="true" />CONFIGURATION</p>
          <CardTitle id="configuration-heading">服务设置</CardTitle>
          <CardDescription>调整会话、视频连接和审计保留的运行边界。</CardDescription>
        </CardHeader>
        <CardContent>
          {restart && <p className="mb-5 flex items-start gap-2 rounded-md border border-[#f2c574]/45 bg-[#30271a] p-3 text-sm leading-6 text-[#f6d08d]" role="status"><CircleAlert size={16} className="mt-1" aria-hidden="true" /><span>有待生效的设置，需要重启服务。{activeRevision !== undefined && `当前运行版本 ${activeRevision}，已保存版本 ${configuration?.revision}。`}</span></p>}
          {configuration && draft ? <form onSubmit={save} noValidate>
            <div className="grid grid-cols-1 gap-x-4 gap-y-5 sm:grid-cols-2">{fields.map(([field, label, minimum, maximum]) => <Label className="grid min-w-0 gap-2" key={field}>
              {label}<Input className="font-mono" type="number" min={minimum} max={maximum} step={1} required value={draft[field]}
                disabled={pending} onChange={event => setDraft({ ...draft, [field]: event.target.value })} />
              <small className="font-mono text-[11px] font-normal text-[#90a7b4]">{minimum}–{maximum}</small>
            </Label>)}</div>
            <fieldset className="my-6 grid gap-4 rounded-md border border-[#354852] bg-[#080f14] p-3">
              <legend className="px-1 font-mono text-[10px] tracking-[0.14em] text-[#57f3e7]">VIDEO MODE</legend>
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
                <Label className="grid gap-2">视频格式<Select value={configuration.video_mode.pixel_format} disabled={pending || !videoModes.length}
                  onChange={event => { const next = videoModes.find(mode => mode.pixel_format === event.target.value && mode.width === configuration.video_mode.width && mode.height === configuration.video_mode.height) ?? videoModes.find(mode => mode.pixel_format === event.target.value); if (next) setConfiguration({ ...configuration, video_mode: next }) }}>
                  {[...new Set(videoModes.map(mode => mode.pixel_format))].map(format => <option key={format} value={format}>{format}</option>)}
                  {!videoModes.length && <option value={configuration.video_mode.pixel_format}>{configuration.video_mode.pixel_format}</option>}
                </Select></Label>
                <Label className="grid gap-2">视频分辨率<Select value={`${configuration.video_mode.width}x${configuration.video_mode.height}`} disabled={pending || !videoModes.length}
                  onChange={event => { const [width, height] = event.target.value.split('x').map(Number); const next = videoModes.find(mode => mode.pixel_format === configuration.video_mode.pixel_format && mode.width === width && mode.height === height); if (next) setConfiguration({ ...configuration, video_mode: next }) }}>
                  {[...new Map(videoModes.filter(mode => mode.pixel_format === configuration.video_mode.pixel_format).map(mode => [`${mode.width}x${mode.height}`, mode])).values()].map(mode => <option key={`${mode.width}x${mode.height}`} value={`${mode.width}x${mode.height}`}>{mode.width} × {mode.height}</option>)}
                  {!videoModes.length && <option value={`${configuration.video_mode.width}x${configuration.video_mode.height}`}>{configuration.video_mode.width} × {configuration.video_mode.height}</option>}
                </Select></Label>
                <Label className="grid gap-2">视频帧率<Select value={String(configuration.video_mode.fps)} disabled={pending || !videoModes.length}
                  onChange={event => { const next = videoModes.find(mode => mode.pixel_format === configuration.video_mode.pixel_format && mode.width === configuration.video_mode.width && mode.height === configuration.video_mode.height && mode.fps === Number(event.target.value)); if (next) setConfiguration({ ...configuration, video_mode: next }) }}>
                  {videoModes.filter(mode => mode.pixel_format === configuration.video_mode.pixel_format && mode.width === configuration.video_mode.width && mode.height === configuration.video_mode.height).map(mode => <option key={mode.fps} value={mode.fps}>{mode.fps} FPS</option>)}
                  {!videoModes.length && <option value={configuration.video_mode.fps}>{configuration.video_mode.fps} FPS</option>}
                </Select></Label>
              </div>
              <p className="m-0 font-mono text-[11px] leading-5 text-[#90a7b4]">当前运行 {activeFps ?? '—'} FPS。保存后需重启服务，采集代理会使用同一模式。</p>
              <p className="m-0 font-mono text-[11px] leading-5 text-[#90a7b4]">固定视频模式 {configuration.video_mode.pixel_format} · {configuration.video_mode.width} × {configuration.video_mode.height} · {activeFps ?? configuration.video_mode.fps} FPS</p>
            </fieldset>
            <Button type="submit" disabled={pending}><Save size={15} aria-hidden="true" />保存设置</Button>
          </form> : !configError && <p className="text-sm text-[#a8bdc8]" role="status">正在读取设置</p>}
          {configError && <p className="mt-4 rounded-md border border-[#ff8a80]/40 bg-[#351c22] p-3 text-sm leading-6 text-[#ffb1aa]" role="alert">{configError}</p>}
          {configNotice && <p className="mt-4 flex items-start gap-2 rounded-md border border-[#57f3e7]/40 bg-[#0e2a2b] p-3 text-sm leading-6 text-[#8df5e6]" role="status"><Check size={16} className="mt-1" aria-hidden="true" />{configNotice}</p>}
        </CardContent>
      </Card>

    </div>
  </main>
}
