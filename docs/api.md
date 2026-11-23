# 本地控制 API

Clash Verge Rev 内置一个仅监听 `127.0.0.1` 的本地 HTTP 服务，向外暴露一组
控制接口，可用于脚本化管理订阅与切换节点。接口与应用的单实例服务共用同一
端口；该端口记录在应用数据目录的 `singleton-instance.json` 中。

## 发现端口

- Linux：`$XDG_DATA_HOME`（或 `~/.local/share`）`/io.github.clash-verge-rev.clash-verge-rev/singleton-instance.json`
- macOS：`~/Library/Application Support/io.github.clash-verge-rev.clash-verge-rev/singleton-instance.json`
- Windows：`%APPDATA%\io.github.clash-verge-rev.clash-verge-rev\singleton-instance.json`
- 开发构建（`verge-dev`）使用带 `.dev` 后缀的目录

文件内容形如 `{"port":33291,"token":"…"}`，`port` 即服务端口。端口在重启间
保持不变（优先复用上次端口）。

## 约定

- 请求与响应均为 JSON；变更类接口要求请求头 `Content-Type: application/json`。
- 该接口当前不要求鉴权（仅监听本机回环地址）。如需远程访问，建议通过 SSH
  端口转发；如需收紧权限，可在服务端为 `/api` 路由启用实例 token 校验。
- 仓库提供了配套脚本 `scripts/verge-api.sh`（bash + curl），自动发现端口，
  用法见 `./scripts/verge-api.sh`。

## 接口

### `GET /api/subscriptions`

列出全部订阅。

```json
{
  "subscriptions": [
    {
      "uid": "Rxxxxxxxx",
      "name": "我的订阅",
      "type": "remote",
      "url": "https://example.com/sub",
      "updated": 1700000000,
      "current": true,
      "extra": { "upload": 0, "download": 1024, "total": 2048, "expire": 0 }
    }
  ]
}
```

`type` 为 `remote` / `local` / `merge` / `script`；`current` 表示当前激活的订阅。

### `POST /api/subscriptions`

添加（导入）订阅。返回 `201` 与新订阅的 `uid`、`name`。

```json
// 请求
{ "url": "https://example.com/sub", "name": "我的订阅", "option": { "with_proxy": true } }
// 响应 201
{ "uid": "Rxxxxxxxx", "name": "我的订阅" }
```

`name` 可省略（此时从订阅响应的文件名推导）；`option` 与界面中的订阅选项一致，
可选字段包括 `user_agent`、`with_proxy`、`self_proxy`、`update_interval`、
`timeout_seconds`、`danger_accept_invalid_certs`、`allow_auto_update`。

### `DELETE /api/subscriptions/{uid}`

删除订阅。返回 `{"uid": "…"}`。

### `POST /api/subscriptions/{uid}/refresh`

刷新指定订阅（重新下载；若为当前订阅会同步重载内核配置）。返回 `{"uid": "…"}`。

### `GET /api/servers`

列出运行内核中的策略组与节点。

```json
{
  "groups": [
    {
      "name": "🚀 节点选择",
      "type": "Selector",
      "now": "香港 01",
      "members": [
        { "name": "香港 01", "type": "Shadowsocks", "alive": true, "delay": 120 }
      ]
    }
  ]
}
```

`delay` 为最近一次测速结果（`0` 表示超时）。`GLOBAL` 虚拟组不在此列表中。

### `POST /api/servers/refresh`

刷新当前激活的订阅并重新返回服务器列表，响应结构与 `GET /api/servers` 相同。

### `POST /api/servers/select`

在策略组中选择节点。选择会写入配置持久化，重启后依然生效。
返回 `{"group": "…", "node": "…"}`。

```json
{ "group": "🚀 节点选择", "node": "香港 01" }
```

## 错误

失败响应统一为：

```json
{ "code": "…", "message": "…" }
```

| 状态码 | code | 场景 |
| --- | --- | --- |
| 400 | `INVALID_REQUEST` | 请求体不是合法 JSON、缺少字段、缺少 Content-Type 请求头 |
| 404 | `NOT_FOUND` | uid / 策略组 / 节点不存在 |
| 500 | `INTERNAL_ERROR` | 内部错误（例如订阅已下载但内核配置未能应用） |
| 502 | `UPSTREAM_FAILED` | 订阅下载失败 |
| 503 | `NOT_READY` | 应用尚未就绪或内核未运行 |

> 应用启动完成前访问接口会得到 503；未知路径由框架返回非 JSON 的 404。

## 示例

```bash
# 假设端口为 33291
curl -s http://127.0.0.1:33291/api/servers

curl -s -X POST -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com/sub"}' \
  http://127.0.0.1:33291/api/subscriptions

curl -s -X POST -H 'Content-Type: application/json' \
  -d '{"group":"🚀 节点选择","node":"香港 01"}' \
  http://127.0.0.1:33291/api/servers/select
```
