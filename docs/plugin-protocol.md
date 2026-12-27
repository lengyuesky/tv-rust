# TV Rust 插件协议 v1

TV Rust 参考 [music-rust 的进程外插件设计](https://github.com/lengyuesky/music-rust/blob/main/docs/plugin-protocol.md)。影视业务使用两类插件，宿主保留 SQLite 事务、用户权限、跨源匹配、媒体探测、进度和最终交付。协议类型见 [tv-plugin-proto](../crates/tv-plugin-proto/src/lib.rs)，Rust 插件可用 [tv-plugin-sdk](../crates/tv-plugin-sdk/src/lib.rs) 注册 Axum 路由。

| 类型 | 调用方向 | 内置实现 |
| --- | --- | --- |
| `source` | 宿主调用搜索、详情和播放地址解析，插件可回调宿主请求上游 JSON | [LunaTV](../plugins/sources/lunatv/src/lib.rs) |
| `service` | 宿主按清单转交客户端请求，插件选择操作并渲染响应 | [飞牛](../plugins/services/fntv/src/lib.rs) |

## 清单和分发

宿主按插件 ID 查找 `{sources,services}/<id>/plugin.json`，优先使用 `TV_DATA_DIR/plugins` 下的本地包。其余搜索位置由 `TV_BUNDLED_PLUGINS` 决定。

- 指定非空目录时，从该目录加载预装包。Docker 镜像构建时将预装清单和程序复制到 `/app/plugins`，并将该变量设为此路径。
- 未设置时，调试版读取工作区 `plugins/` 中的清单，在宿主程序所在目录查找 `tv-plugin-<id>`。release 版只查找本地包。
- 显式设为空字符串时，两种构建都只查找本地包。选用没有本地插件的数据目录即可启动纯宿主。

重启插件沿用已加载的清单。若直接更改清单、挂载点或插件目录结构，请重启宿主。通过管理接口安装、回滚和卸载时，宿主会自动按 ID 重新查找插件并更新挂载点。

`.tar.gz` 根目录直接放置 `plugin.json`、程序和所需资源。清单不超过 256 KiB，压缩包最多 128 MiB，解包最多 256 MiB、2048 个条目。使用包内相对路径，只接受普通文件和目录。以下是源插件清单示例。

```json
{
  "id": "example-source",
  "name": "示例影视源",
  "version": "1.0.0",
  "kind": "source",
  "protocol": 1,
  "entry": {
    "linux-arm64": "bin/linux-arm64/source",
    "linux-amd64": "bin/linux-amd64/source"
  },
  "settings": [{"key":"token","label":"访问令牌","type":"secret"}],
  "source": {
    "instances": "multiple",
    "fields": [{"key":"api","label":"上游 API","type":"string","required":true}]
  }
}
```

- ID 长度 2–32，首字符为小写英文字母，其余可用小写字母、数字和连字符。保留 `host`、`web`。版本遵循 SemVer。`entry` 应包含当前平台键，如 `macos-arm64`、`linux-amd64`。
- `settings` 作用于整个插件，`source.fields` 作用于每个来源。字段键用英文字母开头，可包含字母、数字、下划线，最长 64 字节。类型可为 `string`、`number`、`boolean` 或 `secret`。`required` 缺省为假。`default` 要与字段类型一致，私密字段禁止设置默认值。
- 宿主在密文中记录已保存的私密字段名。升级、回滚和重启时，若新清单把已有私密值的同名字段改为公开类型，宿主会拒绝加载。可移除该字段，或为公开字段使用新键名。早期开发版无字段标记的密文中，公开字符串需由管理员重新填写，来源可改用新来源键重新导入。
- `service` 插件将示例的 `kind` 改为 `service`，用 `"service":{"mounts":["/example"]}` 替换整个 `source` 项。每个挂载点占用一个完整的一级路径段，使用字母、数字、连字符或下划线。`/api`、`/media`、`/web`、`/assets`、`/v1` 为保留路径。宿主的 `/v/native-menu/{access}/{choice}` 优先匹配，校验签发它的服务、会话和来源授权。

插件是以服务账号运行的本机程序，具备该账号的文件和网络权限。进程隔离用于独立升级和故障恢复。安装前请确认发布者可信。宿主仅向新进程传入下面的运行参数，避免继承宿主的其他环境变量。

## 启动与控制

宿主为每次启动分配 Unix 套接字和随机令牌。插件以包根目录为工作目录，从 `TV_PLUGIN_ID`、`TV_PLUGIN_PROTOCOL`、`TV_PLUGIN_SOCKET`、`TV_HOST_SOCKET`、`TV_PLUGIN_TOKEN`、`TV_LOG_LEVEL` 读取参数。双向 HTTP 均使用单个 `Authorization: Bearer <令牌>` 头。套接字权限为 `0600`。宿主通过 stdin 管道保持连接，SDK 在 EOF 时退出。

| 宿主请求 | 成功响应或行为 |
| --- | --- |
| `GET /v1/handshake` | `{"id":"example-source","kind":"source","version":"1.0.0","protocol":1}`，必须与清单一致 |
| `POST /v1/configure` | 接收 `settings` 和 `network`，成功返回 204。网络提示字段为 `allowPrivate`、`maxConcurrent`、`timeoutMs`、`maxBodyBytes` |
| `GET /v1/health` | 返回 204 或 `{"status":"ready","message":"","uptime_ms":5000}` |
| `POST /v1/shutdown` | 返回 204 并退出 |

入口程序调用 `run_source(env!("CARGO_PKG_VERSION"), router)` 或 `run_service(env!("CARGO_PKG_VERSION"), router)`。SDK 提供上述控制接口。业务路由通过 `Extension<PluginContext>` 读取配置，通过 `Extension<HostClient>` 回调宿主。

握手限时 10 秒，配置和健康检查每次限时 3 秒。宿主每秒检查退出状态，每 15 秒探测健康。进程退出或连续三次探测失败后，依次等待 1、5、30、120 秒重启。10 分钟内第五次故障会持久化为 `faulted`，管理员修复后可手工重启。新进程使用新的 `generation`、令牌和套接字。启用中的插件在升级和修改设置时先启动候选进程，通过握手、配置和健康检查后切换。

## 影视源

每个 `api_site` 条目对应一个来源实例。`source.instances` 默认为 `multiple`，`single` 将全部订阅中当前存在的该插件来源限制为一个。下面的订阅同时导入旧式 LunaTV 来源和自定义来源。

```json
{
  "api_site": {
    "legacy": {"name":"原有来源","api":"https://example.org/api.php/provide/vod"},
    "second": {"name":"另一来源","plugin":"example-source","fields":{"api":"https://example.org/movies"}}
  }
}
```

`plugin` 缺省为 `lunatv`。同一订阅内来源键固定绑定插件 ID。宿主把旧式顶层 `api`、`detail` 合并进实例配置，按字段声明验证并下发。私密实例字段放在 `fields` 中。含私密字段的配置通过 AES-256-GCM 加密，绑定到插件或来源 ID，密钥位于数据目录的 `plugin.key`。导出和恢复步骤见 [备份说明](../README.md#升级备份和恢复)。

以下均为 JSON POST。结构和可选字段见 [source.rs](../crates/tv-plugin-proto/src/source.rs)。

| 路径 | 请求字段 | 响应字段 |
| --- | --- | --- |
| `/v1/source/instances/load` | `handle, settings` | `name, capabilities`，能力列表至少包含 `search` |
| `/v1/source/instances/unload` | `handle` | 空对象，重复卸载应成功 |
| `/v1/source/search` | `handle, query, page, page_size` | `items, total, has_more`，`items` 是作品数组 |
| `/v1/source/detail` | `handle, external_id` | `work, lines`，影片外部 ID 要与请求一致 |
| `/v1/source/playback` | `handle, work_external_id, line_key, episode_external_id` | `media`，包含 `url`、可选 `kind` 与 `expires_at` |

宿主按需装载实例。`handle` 仅标识一次装载，插件重启或实例配置变化后重新装载。作品至少要提供 `external_id`、`title` 和 `kind`（`Movie` 或 `TV`）。每部作品最多 30 条线路，每条线路最多 3000 集。每条线路提供 `key`、`name`、`episodes`。每集提供 `external_id`、`title`、从 1 开始的 `number` 以及可选的 `playback_url`。请保持名称与顺序稳定，以延续旧版的影片和单集身份。

静态媒体可直接填写 `playback_url`。留空时宿主在播放或探测前取链。`expires_at` 是 Unix 毫秒时间戳，省略时默认缓存 30 分钟。v1 接受能直接请求的 HTTP/HTTPS 媒体 URL，`media.headers` 必须为空。宿主在入库和取链完成时复核来源配置及插件代次，播放时继续执行账号授权和全局禁止转发策略。

源插件通过 `HostClient::call_value("network/json", &json!({"url": url}))` 请求 `POST /v1/host/network/json`，响应是上游 JSON。宿主对每次重定向复查地址和私网限制，单次请求最多 15 秒、4 MiB。业务错误使用非 2xx 和 `{"error":{"code":"upstream","message":"上游暂不可用"}}`，消息中应去掉凭据和上游地址。

## 客户端服务

宿主按挂载点分发方法和路径，附带 `X-TV-Request-Id` 及 `X-TV-Method`。HEAD 通过 GET 传输，原方法保存在头中。原始查询、正文、Cookie、客户端认证和 Range 留在宿主。服务可直接返回普通 JSON，例如版本信息。涉及账号和播放时，按 [NativeAction](../crates/tv-plugin-proto/src/native.rs) 选择操作，调用 `POST /v1/host/native/execute`。

```json
{"request_id":"来自 X-TV-Request-Id 的值","action":{"operation":"item","id":"影片标识"}}
```

请求标识绑定当前进程和本次外部请求，只能消费一次。宿主根据原请求完成登录、检索、授权、进度或播放操作。普通元数据返回 `{"data":...}`，由服务渲染客户端 JSON。登录令牌、封面、媒体、私密响应和错误返回 `{"ticket":"..."}`。服务应回传状态 204 和 `X-TV-Deliver: <ticket>`，由宿主直接交付原响应。请求取消、超时或完成时清理未消费的票据。具体路由和响应示例见 [飞牛插件](../plugins/services/fntv/src/lib.rs)。

飞牛插件用 `bitrate` 字段传递来源选择码，实际码率见媒体探测结果。播放期间刷新 `StreamList.choices` 时，宿主按已签发菜单的顺序返回仍可用的线路，并通过可选的 `SourceLine.selector` 提供原选择码。插件应优先使用该值，仅在字段缺省时调用 `selector(index)`，参数为从零开始的列表下标。移除失效线路后，客户端仍能用原选择码换源和上报进度。

`PlaybackMenu.selected` 是 `options` 中的下标。按 `direct_order` 生成直链列表时，由插件将它转换为所选项在直链列表中的位置。各项继续使用 `MenuOption.selector`。

在禁止转发的情况下，宿主可能为 Runner 2 的当前 HLS 来源直接交付上游地址。插件按原样渲染本站菜单地址，直链菜单必须包含空对象 `header: {}`。起播或切源返回的 `play_link` 可省略 `header`。宿主仅在 HTTP 200、`code=0`、媒体请求头为空且地址精确匹配时，将选中项的 `url` 或 `play_link` 替换为上游地址。该映射只在本次请求内有效。播放器回传完整地址时，宿主按登录会话和地址哈希定位原菜单与播放记录。

## 管理接口和发布

`/api/plugins` 系列接口要求管理员登录。写请求使用 `X-TV-Request: 1` 并通过同源检查。管理台在 `GET /api/plugins` 获取状态、字段定义和脱敏设置，`GET /api/plugins/index` 获取插件目录。

1. `POST /api/plugins/preview` 接收 `application/octet-stream` 包体或 JSON `{url,sha256?}`。从索引安装时同时提交 `id,kind,version,size,sha256`。宿主检查摘要、包大小、清单、本机入口和挂载冲突，返回预检结果及绑定登录会话的 `token`，有效期 600 秒。
2. `POST /api/plugins/install` 提交 `{"token":"..."}`。切换使用数据卷内的 `.staging`、`.change` 和 `.backup` 目录，重启时根据完成标记恢复中断的操作。
3. `PATCH /api/plugins/{id}/settings` 提交 `{"settings":{...}}`，省略的字段保留原值。管理接口只显示私密字段是否已设置。`POST /api/plugins/{id}/{enable|disable|restart|rollback}` 管理进程和本地版本，`DELETE /api/plugins/{id}` 卸载本地包。

运行 `node scripts/package-plugins.mjs --check` 校验内置清单、版本与目录。将两种架构的程序分别放入 `<输入目录>/linux-amd64/` 和 `<输入目录>/linux-arm64/`，再运行 `node scripts/package-plugins.mjs <输入目录> <输出目录> <发布下载根地址>` 生成安装包、`index.json` 和 `SHA256SUMS`。目录格式见 [随包索引](../plugins/index.json) 和 [打包脚本](../scripts/package-plugins.mjs)。
