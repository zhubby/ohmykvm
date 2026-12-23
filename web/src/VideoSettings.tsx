import { useEffect, useState } from 'react'
import { Check, CircleAlert, LoaderCircle, Settings2 } from 'lucide-react'
import { Button } from './components/ui/button'

type VideoMode = { pixel_format: string; width: number; height: number; fps: number }
type Configuration = {
  schema_version: number
  revision: number
  session_lifetime_seconds: number
  video_write_timeout_seconds: number
  audit_retention_events: number
  max_video_viewers: number
  max_control_connections: number
  video_mode: VideoMode
}
type ConfigurationResponse = { configuration: Configuration; restart_required: boolean }
type CapabilitiesResponse = { video?: { value?: { modes?: VideoMode[] } } }

function csrfToken() {
  return document.cookie.split('; ').find(value => value.startsWith('ohmykvm_csrf='))?.slice('ohmykvm_csrf='.length) ?? ''
}

function sameMode(left: VideoMode, right: VideoMode) {
  return left.pixel_format === right.pixel_format && left.width === right.width && left.height === right.height && left.fps === right.fps
}

export default function VideoSettings({ activeMode, closeSignal = 0, onOpenChange }: { activeMode?: { width: number; height: number; fps: number }; closeSignal?: number; onOpenChange?: (open: boolean) => void }) {
  const [open, setOpen] = useState(false)
  const [configuration, setConfiguration] = useState<Configuration | null>(null)
  const [modes, setModes] = useState<VideoMode[]>([])
  const [draft, setDraft] = useState<VideoMode | null>(null)
  const [loading, setLoading] = useState(false)
  const [pending, setPending] = useState(false)
  const [notice, setNotice] = useState('')
  const [failure, setFailure] = useState('')

  useEffect(() => {
    if (closeSignal > 0) setOpen(false)
  }, [closeSignal])

  useEffect(() => {
    if (!open || configuration) return
    const controller = new AbortController()
    setLoading(true)
    setFailure('')
    Promise.all([
      fetch('/api/v1/configuration', { cache: 'no-store', signal: controller.signal }),
      fetch('/api/v1/capabilities', { cache: 'no-store', signal: controller.signal }),
    ]).then(async ([configurationResponse, capabilitiesResponse]) => {
      if (!configurationResponse.ok || !capabilitiesResponse.ok) throw new Error()
      const saved = await configurationResponse.json() as ConfigurationResponse
      const capabilities = await capabilitiesResponse.json() as CapabilitiesResponse
      setConfiguration(saved.configuration)
      setDraft(saved.configuration.video_mode)
      setModes(capabilities.video?.value?.modes ?? [])
    }).catch(error => {
      if (error instanceof DOMException && error.name === 'AbortError') return
      setFailure('无法读取视频模式')
    }).finally(() => setLoading(false))
    return () => controller.abort()
  }, [open, configuration])

  const current = draft ?? (activeMode ? { pixel_format: 'MJPG', ...activeMode } : null)
  const available = modes.length ? modes : current ? [current] : []
  const formats = [...new Set(available.map(mode => mode.pixel_format))]
  const resolutions = [...new Map(available.filter(mode => mode.pixel_format === current?.pixel_format).map(mode => [`${mode.width}x${mode.height}`, mode])).values()]
  const frameRates = available.filter(mode => mode.pixel_format === current?.pixel_format && mode.width === current?.width && mode.height === current?.height)

  const toggleOpen = () => {
    setOpen(value => {
      const next = !value
      onOpenChange?.(next)
      return next
    })
  }

  const choose = (next: VideoMode) => {
    setDraft(next)
    setNotice('')
  }

  const chooseFormat = (format: string) => {
    const next = available.find(mode => mode.pixel_format === format && mode.width === current?.width && mode.height === current?.height)
      ?? available.find(mode => mode.pixel_format === format)
    if (next) choose(next)
  }

  const chooseResolution = (value: string) => {
    const [width, height] = value.split('x').map(Number)
    const next = available.find(mode => mode.pixel_format === current?.pixel_format && mode.width === width && mode.height === height)
    if (next) choose(next)
  }

  const save = async () => {
    if (!configuration || !draft || pending || sameMode(configuration.video_mode, draft)) return
    setPending(true)
    setNotice('')
    setFailure('')
    try {
      const response = await fetch('/api/v1/configuration', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrfToken() },
        body: JSON.stringify({ ...configuration, video_mode: draft }),
        signal: AbortSignal.timeout(10000),
      })
      if (!response.ok) throw new Error()
      const result = await response.json() as ConfigurationResponse
      setConfiguration(result.configuration)
      setDraft(result.configuration.video_mode)
      setNotice(result.restart_required ? '已保存，重启服务后生效' : '视频模式已更新')
    } catch {
      setFailure('保存视频模式失败，请稍后重试')
    } finally {
      setPending(false)
    }
  }

  return <div className="video-settings-tool">
    <Button variant="ghost" size="icon" aria-label="视频设置" title="视频设置" aria-expanded={open} onClick={toggleOpen}>
      <Settings2 size={17} />
    </Button>
    {open && <div className="video-settings-panel" role="dialog" aria-label="视频设置面板">
      <div className="video-settings-heading"><div><span className="eyebrow">VIDEO MODE</span><strong>视频设置</strong></div><span className="video-settings-current">{current ? `${current.width} × ${current.height}` : '读取中'}</span></div>
      {loading && <p className="video-settings-message" role="status"><LoaderCircle size={14} className="spin" />正在读取采集卡模式</p>}
      {!loading && failure && <p className="video-settings-message is-error" role="alert"><CircleAlert size={14} />{failure}</p>}
      {!loading && !failure && current && <>
        <div className="video-setting-group"><span>格式</span><div className="video-setting-options" role="group" aria-label="视频格式">
          {formats.map(format => <button key={format} type="button" className={format === current.pixel_format ? 'is-selected' : ''} aria-pressed={format === current.pixel_format} onClick={() => chooseFormat(format)}>{format}</button>)}
        </div></div>
        <div className="video-setting-group"><span>分辨率</span><div className="video-setting-options is-wrap" role="group" aria-label="视频分辨率">
          {resolutions.map(mode => { const value = `${mode.width}x${mode.height}`; return <button key={value} type="button" className={value === `${current.width}x${current.height}` ? 'is-selected' : ''} aria-pressed={value === `${current.width}x${current.height}`} onClick={() => chooseResolution(value)}>{mode.width} × {mode.height}</button> })}
        </div></div>
        <div className="video-setting-group"><span>帧率</span><div className="video-setting-options" role="group" aria-label="视频帧率">
          {frameRates.map(mode => <button key={mode.fps} type="button" className={mode.fps === current.fps ? 'is-selected' : ''} aria-pressed={mode.fps === current.fps} onClick={() => choose(mode)}>{mode.fps} FPS</button>)}
        </div></div>
        <Button className="video-settings-save" size="sm" disabled={pending || sameMode(configuration?.video_mode ?? current, current)} onClick={() => void save()}>
          {pending ? <LoaderCircle size={14} className="spin" /> : <Check size={14} />}应用视频模式
        </Button>
        {notice && <p className="video-settings-message is-success" role="status"><Check size={14} />{notice}</p>}
      </>}
    </div>}
  </div>
}
