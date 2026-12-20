import { useCallback, useEffect, useRef, useState } from 'react'
import { Button } from './components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from './components/ui/card'
import { Input } from './components/ui/input'
import { Label } from './components/ui/label'
import { Select } from './components/ui/select'

type Role = 'admin' | 'operator' | 'viewer'
type User = { id: string; username: string; role: Role }
type Configuration = {
  schema_version: number; revision: number; session_lifetime_seconds: number
  video_write_timeout_seconds: number; audit_retention_events: number
  max_video_viewers: number; max_control_connections: number
  video_mode: { pixel_format: string; width: number; height: number; fps: number }
}
type ConfigurationResponse = { configuration: Configuration; active_revision?: number; restart_required: boolean }
const fields = [
  ['session_lifetime_seconds', '会话有效期（秒）', 300, 28800],
  ['video_write_timeout_seconds', '视频写入超时（秒）', 1, 30],
  ['audit_retention_events', '保留审计事件数', 100, 100000],
  ['max_video_viewers', '最大视频连接数', 1, 8],
  ['max_control_connections', '最大控制连接数', 1, 16],
] as const
type Setting = typeof fields[number][0]
type Draft = Record<Setting, string>
const roleNames: Record<Role, string> = { admin: '管理员', operator: '操作员', viewer: '观察者' }

class ApiError extends Error {
  constructor(readonly status: number) { super('请求失败') }
}

function csrfToken() {
  return document.cookie.split('; ').find(value => value.startsWith('ohmykvm_csrf='))?.slice('ohmykvm_csrf='.length) ?? ''
}

function passwordValid(value: string) {
  const bytes = new TextEncoder().encode(value).length
  return bytes >= 12 && bytes <= 1024
}

function Roles({ value, onChange }: { value: Role; onChange: (role: Role) => void }) {
  return <Select value={value} onChange={event => onChange(event.target.value as Role)}>
    {Object.entries(roleNames).map(([role, name]) => <option key={role} value={role}>{name}</option>)}
  </Select>
}

export default function AdminSettings({ onClose, onSessionEnd }: {
  onClose: () => void; onSessionEnd: () => void
}) {
  const [configuration, setConfiguration] = useState<Configuration | null>(null)
  const [draft, setDraft] = useState<Draft | null>(null)
  const [restart, setRestart] = useState(false)
  const [activeRevision, setActiveRevision] = useState<number | undefined>()
  const [configNotice, setConfigNotice] = useState('')
  const [configError, setConfigError] = useState('')
  const [users, setUsers] = useState<User[]>([])
  const [usersLoaded, setUsersLoaded] = useState(false)
  const [userNotice, setUserNotice] = useState('')
  const [userError, setUserError] = useState('')
  const [pending, setPending] = useState(false)
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [role, setRole] = useState<Role>('viewer')
  const [editing, setEditing] = useState<User | null>(null)
  const [editPassword, setEditPassword] = useState('')
  const [deleting, setDeleting] = useState<User | null>(null)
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
      if (response.status === 401 || response.status === 403) onSessionEnd()
      if (!response.ok) throw new ApiError(response.status)
      return response
    } finally {
      requests.current.delete(controller)
    }
  }, [onSessionEnd])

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
    void request('users').then(response => response.json()).then(result => {
      if (!stopped) { setUsers(result.users); setUsersLoaded(true) }
    }).catch(() => { if (!stopped) setUserError('无法读取用户列表，请关闭后重试') })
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

  const refreshUsers = async () => {
    const response = await request('users')
    setUsers((await response.json()).users)
  }

  const changeUser = async (action: 'create' | 'update' | 'delete', event?: React.FormEvent) => {
    event?.preventDefault()
    if (pending) return
    setUserError('')
    setUserNotice('')
    if (action === 'create' && (!/^[A-Za-z0-9_.-]{1,64}$/.test(username) || !passwordValid(password))) {
      setUserError('账号须为 1–64 位英文字母、数字、下划线、点或短横线，密码须为 12–1024 字节')
      return
    }
    if (action === 'update' && editPassword && !passwordValid(editPassword)) {
      setUserError('新密码须为 12–1024 字节')
      return
    }
    setPending(true)
    try {
      if (action === 'create') {
        await request('users', { method: 'POST', body: JSON.stringify({ username, password, role }) })
        setUsername('')
        setRole('viewer')
      } else if (action === 'update' && editing) {
        await request('users/' + encodeURIComponent(editing.id), { method: 'PUT',
          body: JSON.stringify({ role: editing.role, ...(editPassword ? { password: editPassword } : {}) }) })
        setEditing(null)
      } else if (action === 'delete' && deleting) {
        await request('users/' + encodeURIComponent(deleting.id), { method: 'DELETE' })
        setDeleting(null)
      }
      await refreshUsers()
      setUserNotice(action === 'create' ? '用户已创建' : action === 'delete'
        ? '用户已删除，受影响用户的会话已撤销' : '用户已更新，受影响用户的会话已撤销')
    } catch (failure) {
      setUserError(failure instanceof ApiError && failure.status === 409
        ? '无法完成更改。请保留至少一位管理员，并确认账号没有重复'
        : '用户更改失败，请稍后重试')
    } finally {
      setPassword('')
      setEditPassword('')
      setPending(false)
    }
  }

  return <main className="mx-auto w-[min(1050px,94%)] pb-9">
    <div className="my-6 flex flex-wrap items-center justify-between gap-4 sm:my-7"><h1 className="text-2xl font-semibold tracking-tight text-slate-100" ref={heading} tabIndex={-1}>设置与用户管理</h1>
      <Button variant="outline" onClick={onClose}>返回控制台</Button></div>
    <p className="mb-5 text-sm text-slate-400">管理期间已停止键鼠输入并归还控制权。</p>
    <Card className="mb-5" aria-labelledby="configuration-heading">
      <CardHeader><CardTitle id="configuration-heading">服务设置</CardTitle><CardDescription>调整会话、视频连接和审计保留的运行边界。</CardDescription></CardHeader>
      <CardContent>
      {restart && <p className="mb-4 rounded-md border border-amber-400/30 bg-amber-400/10 p-3 text-sm text-amber-300" role="status">有待生效的设置，需要重启服务。{activeRevision !== undefined && `当前运行版本 ${activeRevision}，已保存版本 ${configuration?.revision}。`}</p>}
      {configuration && draft ? <form onSubmit={save} noValidate>
        <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">{fields.map(([field, label, minimum, maximum]) => <Label className="grid gap-1.5" key={field}>
          {label}<Input type="number" min={minimum} max={maximum} step={1} required value={draft[field]}
            disabled={pending} onChange={event => setDraft({ ...draft, [field]: event.target.value })} />
          <small className="text-xs text-slate-500">{minimum}–{maximum}</small></Label>)}</div>
        <p className="my-4 text-sm text-slate-400">固定视频模式 {configuration.video_mode.pixel_format} · {configuration.video_mode.width} × {configuration.video_mode.height} · {configuration.video_mode.fps} FPS</p>
        <Button type="submit" disabled={pending}>保存设置</Button>
      </form> : !configError && <p role="status">正在读取设置</p>}
      {configError && <p className="mt-3 text-sm text-rose-300" role="alert">{configError}</p>}
      {configNotice && <p className="mt-3 text-sm text-emerald-300" role="status">{configNotice}</p>}
      </CardContent>
    </Card>
    <Card aria-labelledby="users-heading">
      <CardHeader><CardTitle id="users-heading">用户管理</CardTitle><CardDescription>更改角色、密码或删除账号会撤销该用户的现有会话。至少保留一位管理员。</CardDescription></CardHeader>
      <CardContent>
      {usersLoaded ? <ul className="my-4 divide-y divide-slate-800/80">{users.map(user => <li className="flex flex-wrap items-center justify-between gap-3 py-4" key={user.id}>
        <div className="grid gap-1"><strong>{user.username}</strong><span className="text-xs text-slate-400">{roleNames[user.role]}</span></div>
        <div className="flex flex-wrap gap-2"><Button variant="outline" size="sm" disabled={pending} aria-label={`编辑用户 ${user.username}`}
          onClick={() => { setEditing(user); setDeleting(null); setEditPassword('') }}>编辑</Button>
          <Button variant="destructive" size="sm" disabled={pending} aria-label={`删除用户 ${user.username}`}
            onClick={() => { setDeleting(user); setEditing(null); setEditPassword('') }}>删除</Button></div>
      </li>)}</ul> : !userError && <p role="status">正在读取用户</p>}
      {editing && <form className="mt-5 grid gap-3 border-t border-slate-800/80 pt-5" onSubmit={event => void changeUser('update', event)}>
        <h3>编辑用户 {editing.username}</h3>
        <Label className="grid gap-1.5">用户角色<Roles value={editing.role} onChange={value => setEditing({ ...editing, role: value })} /></Label>
        <Label className="grid gap-1.5">新密码<Input type="password" autoComplete="new-password" value={editPassword} disabled={pending}
          onChange={event => setEditPassword(event.target.value)} /></Label>
        <p className="text-sm text-slate-400">留空保留现有密码，修改时须为 12–1024 字节。</p>
        <div className="flex flex-wrap gap-2"><Button type="submit" disabled={pending}>保存用户</Button>
          <Button variant="outline" type="button" disabled={pending} onClick={() => { setEditing(null); setEditPassword('') }}>取消编辑</Button></div>
      </form>}
      {deleting && <div className="mt-5 rounded-md border border-rose-500/60 bg-rose-950/30 p-4" role="group" aria-label="确认删除用户">
        <p>确认删除用户 {deleting.username}？该用户的会话将被撤销。</p>
        <div className="mt-3 flex flex-wrap gap-2"><Button variant="destructive" disabled={pending} onClick={() => void changeUser('delete')}>确认删除</Button>
          <Button variant="outline" disabled={pending} onClick={() => setDeleting(null)}>取消删除</Button></div>
      </div>}
      <form className="mt-5 grid gap-3 border-t border-slate-800/80 pt-5" onSubmit={event => void changeUser('create', event)}>
        <h3>创建用户</h3>
        <div className="grid grid-cols-1 gap-4 sm:grid-cols-2"><Label className="grid gap-1.5">新用户账号<Input autoComplete="off" required maxLength={64}
          value={username} disabled={pending} onChange={event => setUsername(event.target.value)} /></Label>
          <Label className="grid gap-1.5">初始密码<Input type="password" autoComplete="new-password" required value={password}
            disabled={pending} onChange={event => setPassword(event.target.value)} /></Label>
          <Label className="grid gap-1.5">新用户角色<Roles value={role} onChange={setRole} /></Label></div>
        <p className="text-sm text-slate-400">密码长度为 12–1024 字节。</p>
        <Button className="w-fit" type="submit" disabled={pending || !usersLoaded}>创建用户</Button>
      </form>
      {userError && <p className="mt-3 text-sm text-rose-300" role="alert">{userError}</p>}
      {userNotice && <p className="mt-3 text-sm text-emerald-300" role="status">{userNotice}</p>}
      </CardContent>
    </Card>
  </main>
}
