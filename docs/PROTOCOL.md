# ohmykvm 协议 v1

协议版本固定为 `1`。控制面把视频、HID、设备发现和电源代理视为独立边界。没有实际探测结果时，能力必须使用 `unknown` 或 `offline`，不能用模拟值冒充真实设备。

## 输入 WebSocket

客户端消息包含 `version`、`type`、`seq`、`sent_at`、`request_id`、`lease_id` 和 `payload`。`seq` 在同一租约内严格递增，`sent_at` 只用于诊断。服务端使用单调时钟判断租约，不信任浏览器时间。

支持 `key_down`、`key_up`、`mouse_move`、`mouse_button`、`mouse_wheel`、`release_all` 和 `ping`。所有输入先检查会话、角色、租约、序号、范围和代理状态。代理写入失败时返回错误，禁止自动重放。

## 能力状态

代理能力使用 `state`、`value` 和 `reason`。`available` 才能读取 `value`。`unknown` 表示尚未探测，`offline` 表示设备缺失，`degraded` 表示设备存在但部分功能不可用。

## 控制权状态机

申请成功后租约绑定会话和 WebSocket 连接。每秒发送一次应用层 `ping`，连续 2.5 秒没有有效心跳即释放全部键鼠。旧租约的输入、`release_all` 和断开回调都必须在租约 ID 或连接 ID 校验失败时丢弃。清零完成后才允许新连接接管。

## 故障注入

模拟代理应能注入无帧、慢客户端、设备离线、写入失败、服务重启和重新枚举。故障注入只存在于开发配置，生产配置不得从网络请求动态开启。
