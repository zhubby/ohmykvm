import { useCallback, useEffect, useRef, useState } from 'react'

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
  return <select value={value} onChange={event => onChange(event.target.value as Role)}>
    {Object.entries(roleNames).map(([role, name]) => <option key={role} value={role}>{name}</option>)}
  </select>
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

  return <main className="workspace admin-settings">
    <div className="heading admin-heading"><h1 ref={heading} tabIndex={-1}>设置与用户管理</h1>
      <button onClick={onClose}>返回控制台</button></div>
    <p className="admin-intro">管理期间已停止键鼠输入并归还控制权。</p>
    <section className="panel admin-panel" aria-labelledby="configuration-heading">
      <h2 id="configuration-heading">服务设置</h2>
      {restart && <p className="admin-banner" role="status">有待生效的设置，需要重启服务。{activeRevision !== undefined && `当前运行版本 ${activeRevision}，已保存版本 ${configuration?.revision}。`}</p>}
      {configuration && draft ? <form onSubmit={save} noValidate>
        <div className="settings-grid">{fields.map(([field, label, minimum, maximum]) => <label key={field}>
          {label}<input type="number" min={minimum} max={maximum} step={1} required value={draft[field]}
            disabled={pending} onChange={event => setDraft({ ...draft, [field]: event.target.value })} />
          <small>{minimum}–{maximum}</small></label>)}</div>
        <p className="fixed-video">固定视频模式 {configuration.video_mode.pixel_format} · {configuration.video_mode.width} × {configuration.video_mode.height} · {configuration.video_mode.fps} FPS</p>
        <button type="submit" disabled={pending}>保存设置</button>
      </form> : !configError && <p role="status">正在读取设置</p>}
      {configError && <p role="alert">{configError}</p>}
      {configNotice && <p role="status">{configNotice}</p>}
    </section>
    <section className="panel admin-panel" aria-labelledby="users-heading">
      <h2 id="users-heading">用户管理</h2>
      <p>更改角色、密码或删除账号会撤销该用户的现有会话。至少保留一位管理员。</p>
      {usersLoaded ? <ul className="admin-users">{users.map(user => <li key={user.id}>
        <div><strong>{user.username}</strong><span>{roleNames[user.role]}</span></div>
        <div className="admin-actions"><button disabled={pending} aria-label={`编辑用户 ${user.username}`}
          onClick={() => { setEditing(user); setDeleting(null); setEditPassword('') }}>编辑</button>
          <button disabled={pending} aria-label={`删除用户 ${user.username}`}
            onClick={() => { setDeleting(user); setEditing(null); setEditPassword('') }}>删除</button></div>
      </li>)}</ul> : !userError && <p role="status">正在读取用户</p>}
      {editing && <form className="admin-user-form" onSubmit={event => void changeUser('update', event)}>
        <h3>编辑用户 {editing.username}</h3>
        <label>用户角色<Roles value={editing.role} onChange={value => setEditing({ ...editing, role: value })} /></label>
        <label>新密码<input type="password" autoComplete="new-password" value={editPassword} disabled={pending}
          onChange={event => setEditPassword(event.target.value)} /></label>
        <p>留空保留现有密码，修改时须为 12–1024 字节。</p>
        <div className="admin-actions"><button type="submit" disabled={pending}>保存用户</button>
          <button type="button" disabled={pending} onClick={() => { setEditing(null); setEditPassword('') }}>取消编辑</button></div>
      </form>}
      {deleting && <div className="delete-confirm" role="group" aria-label="确认删除用户">
        <p>确认删除用户 {deleting.username}？该用户的会话将被撤销。</p>
        <div className="admin-actions"><button className="release" disabled={pending} onClick={() => void changeUser('delete')}>确认删除</button>
          <button disabled={pending} onClick={() => setDeleting(null)}>取消删除</button></div>
      </div>}
      <form className="admin-user-form" onSubmit={event => void changeUser('create', event)}>
        <h3>创建用户</h3>
        <div className="settings-grid"><label>新用户账号<input autoComplete="off" required maxLength={64}
          value={username} disabled={pending} onChange={event => setUsername(event.target.value)} /></label>
          <label>初始密码<input type="password" autoComplete="new-password" required value={password}
            disabled={pending} onChange={event => setPassword(event.target.value)} /></label>
          <label>新用户角色<Roles value={role} onChange={setRole} /></label></div>
        <p>密码长度为 12–1024 字节。</p>
        <button type="submit" disabled={pending || !usersLoaded}>创建用户</button>
      </form>
      {userError && <p role="alert">{userError}</p>}
      {userNotice && <p role="status">{userNotice}</p>}
    </section>
  </main>
}
