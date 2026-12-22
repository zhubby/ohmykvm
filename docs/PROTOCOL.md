# ohmykvm 协议 v1

协议版本固定为 `1`。控制面把视频、HID、设备发现和电源代理视为独立边界。没有实际探测结果时，能力必须使用 `unknown` 或 `offline`，不能用模拟值冒充真实设备。

## 输入 WebSocket

客户端消息包含 `version`、`type`、`seq`、`sent_at`、`request_id`、`lease_id` 和 `payload`。`seq` 在同一租约内严格递增，`sent_at` 只用于诊断。服务端使用单调时钟判断租约，不信任浏览器时间。

支持 `key_down`、`key_up`、`mouse_move`、`mouse_button`、`mouse_wheel`、`release_all` 和 `ping`。所有输入先检查会话、角色、租约、序号、范围和代理状态。代理写入失败时返回错误，禁止自动重放。

## 能力状态

代理能力使用 `state`、`value` 和 `reason`。`available` 才能读取 `value`。`unknown` 表示尚未探测，`offline` 表示设备缺失，`degraded` 表示设备存在但部分功能不可用。

## 控制权状态机

管理员和操作员的前台控制台在画面、设备状态和控制通道就绪后自动申请租约。查看者不申请，其他会话占用时等待空闲。申请成功后租约绑定会话和 WebSocket 连接。每秒发送一次应用层 `ping`，连续 2.5 秒没有有效心跳即释放全部键鼠。旧租约的输入、`release_all` 和断开回调都必须在租约 ID 或连接 ID 校验失败时丢弃。清零完成后才允许新连接接管。

| 当前状态 | 事件与校验 | 结果 |
| --- | --- | --- |
| 无租约 | 当前会话的连接申请，设备握手与清零成功 | 返回新租约，绑定该连接 |
| 已有租约 | 任意连接再次申请 | `control_busy`，原租约保持 |
| 已有租约 | ID、连接和递增序号有效的输入，代理写入成功 | `input_ack`，更新输入空闲时间 |
| 已有租约 | 有效 `ping` 且代理续约成功 | `pong`，只更新心跳截止时间 |
| 已有租约 | 过期、归还、注销、撤权、断连或停机 | 撤销租约并发送全释放报告，停止输入 |
| 已有租约 | 代理通信或写入失败 | 撤销租约、丢弃设备连接与本次输入，停止输入 |
| 设备故障后 | 新申请且重新握手、清零与授权成功 | 新租约，只处理新事件 |

`release_all` 清空按键和按钮，保留仍有效的控制租约。归还控制权使用 REST DELETE。
格式正确且租约匹配的消息会消费序号，即使载荷范围无效。重试应使用更大序号。
`lease_expired` 通知当前使用统一的 `heartbeat_timeout` 原因字段，涵盖空闲、总时长和设备失联撤销。
客户端以租约结束处理，不应据该字段诊断物理故障。

## 错误与恢复

REST 错误为 `{"error":"code"}`。WebSocket 输入错误的 `type` 为 `input_error`，
可解析的消息附回原 `request_id`、`seq` 和 `lease_id`，客户端不得自动重放输入。

| 错误码 | 含义与处理 |
| --- | --- |
| `session_required`、`forbidden`、`origin_denied`、`csrf_invalid` | 会话或权限检查失败，停止控制并按状态重新认证 |
| `control_busy` | 已有控制者，等待空闲 |
| `connection_not_found` | 连接不属于当前会话，重新建立 WebSocket |
| `no_lease`、`lease_invalid` | 租约已结束或不属于本连接，清空本地按键状态 |
| `sequence_rejected` | 重复或倒退序号被丢弃，禁止重放 |
| `invalid_json`、`invalid_message`、`invalid_payload` | 消息格式或字段不符 |
| `invalid_input`、`invalid_usage`、`invalid_button`、`invalid_delta`、`key_rollover` | 输入类型、USB usage、按钮、位移或同时按键数量超限 |
| `hid_unavailable` | 设备未确认或输入写入失败，暂停输入，恢复后重新申请 |
| `video_unavailable` | 设备模式下没有可用新帧，清除画面并等待恢复 |
| `rate_limited`、`connection_limit` | 速率或连接数超限，退避后重试管理或建连请求 |
| `storage_error` | 持久化失败，管理操作失败可见，输入释放仍由独立 watchdog 保证 |

版本 1 允许响应增加可选字段。变更消息含义、必填字段或输入范围须升级协议版本。

## 故障注入

模拟代理应能注入无帧、慢客户端、设备离线、写入失败、服务重启和重新枚举。故障注入只存在于开发配置，生产配置不得从网络请求动态开启。

## 本机设备通信

采集 socket 传输 4 字节大端 JSON header 长度、header 和指定长度的 JPEG。header 上限 4096 字节，
JPEG 上限 8 MiB，版本为 1。状态包没有 JPEG，帧序列严格递增，状态序列不能倒退。连接和整包读取各限时 1 秒。
设备失败时发送无可用值的离线或降级状态，服务端清除旧画面，新的设备连接不继承旧帧。

HID socket 使用单行 JSON。首次 `hello` 返回设备端会话，后续 `grant`、`renew`、`write`、`revoke`
携带该会话。设备端分别校验递增 generation 与 sequence，租约最长 2500 毫秒，服务端每次请求共用
100 毫秒读写截止时间。只在键盘和鼠标两份完整报告写入成功后确认输入。传输失败丢弃连接及输入，
重新握手不重放旧报告。相对鼠标位移和滚轮只用于当前事件。

控制租约输入空闲上限为 5 分钟，总时长上限为 1 小时，两者独立于 2.5 秒心跳截止时间。
有效输入更新空闲截止时间，心跳只更新心跳截止时间。达到任一上限均需重新申请控制权。
输入拒绝返回 `hid_unavailable` 时控制权已撤销。审计只记录固定的拒绝动作，每连接每秒最多一条。
