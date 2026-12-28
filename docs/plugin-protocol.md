# TV Rust 插件协议 v1

TV Rust 默认以纯宿主运行。Docker 镜像包含宿主、管理网页和媒体工具，影视源与客户端服务使用独立安装包。新数据目录启动时，`GET /api/health` 返回的 `plugins` 为 `{}`。管理员在“设置 → 插件管理”安装所需插件。宿主负责账号、授权、SQLite 事务、跨源匹配、媒体探测、进度和最终交付。

| 类型 | 插件职责 | 独立实现 |
| --- | --- | --- |
| `source` | 声明支持的订阅格式、解析并校验来源配置、执行搜索、获取详情和播放地址 | [LunaTV](../plugins/sources/lunatv/src/lib.rs) |
| `service` | 注册客户端路由、选择宿主操作、渲染对应协议的响应 | [飞牛播放器服务](../plugins/services/fntv/src/lib.rs) |

进程模型参考 [music-rust](https://github.com/lengyuesky/music-rust/blob/main/docs/plugin-protocol.md)。协议定义见 [tv-plugin-proto](../crates/tv-plugin-proto/src/lib.rs)，Rust 插件可使用 [tv-plugin-sdk](../crates/tv-plugin-sdk/src/lib.rs) 注册 Axum 路由。

## 插件发现和清单

调试版和发布版使用相同的搜索顺序。按插件 ID 查找 `sources/<id>/plugin.json` 或 `services/<id>/plugin.json`，优先使用第一个匹配的目录。

1. `TV_DATA_DIR/plugins` 是管理页安装目录，Docker 中为 `/data/plugins`，接口标记 `origin=local`。
2. 部署者可将 `TV_BUNDLED_PLUGINS` 显式设为额外的已解包目录，接口标记 `origin=bundled`。变量未设置或为空时只查找本地安装目录。镜像默认采用这一行为。

源码构建后也要安装插件。只替换入口程序且握手信息仍匹配清单时，在管理页重启该插件即可。手工更改清单、挂载点或插件目录结构后请重启宿主。通过管理接口安装、回滚或卸载时，宿主会自动重读对应清单并更新挂载点。卸载本地包后，显式配置的外部目录中同 ID 的兼容版本可重新生效。[发现实现](../src/plugin/discovery.rs)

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
    "subscription_hint": "每行填写一个来源，依次提供来源键、显示名称和 API 地址，用逗号分隔。",
    "fields": [{"key":"api","label":"上游 API","type":"string","required":true}]
  }
}
```

- ID 长度 2–32，首字符为小写英文字母，其余可用小写字母、数字和连字符。保留 `host`、`web`。版本遵循 SemVer。`entry` 应包含当前平台键，如 `macos-arm64`、`linux-amd64`。
- `settings` 作用于整个插件，`source.fields` 作用于每个来源。字段键用英文字母开头，可包含字母、数字、下划线，最长 64 字节。类型可为 `string`、`number`、`boolean` 或 `secret`。`required` 缺省为假。`default` 要与字段类型一致，私密字段禁止设置默认值。
- 宿主在密文中记录已保存的私密字段名。升级、回滚和重启时，若新清单把已有私密值的同名字段改为公开类型，宿主会拒绝加载。可移除该字段，或为公开字段使用新键名。早期开发版无字段标记的密文中，公开字符串需由管理员重新填写，来源可改用新来源键重新导入。
- `source.subscription_hint` 和 `service.connection_hint` 是 v1 的可选字段。填写时需提供非空提示，最长 512 字节。网页直接展示插件提供的文字。前者同时声明插件实现了订阅解析接口，后者说明客户端的连接方法。

服务插件清单使用 `kind=service`，并在 `service.mounts` 中声明一个或多个挂载点。以下示例使用一级路径 `/example`。

```json
{
  "id": "example-service",
  "name": "示例播放器服务",
  "version": "1.0.0",
  "kind": "service",
  "protocol": 1,
  "entry": {
    "linux-arm64": "bin/linux-arm64/service",
    "linux-amd64": "bin/linux-amd64/service"
  },
  "service": {
    "mounts": ["/example"],
    "connection_hint": "在播放器的服务器地址后追加 /example，再用当前账号登录。"
  }
}
```

挂载点可写成字符串或 `{"path":"/example"}`，占用一个完整的一级路径段。路径段限 1–64 个字母、数字、连字符或下划线。`/api`、`/media`、`/web`、`/assets`、`/v1` 为保留路径。宿主的 `/v/native-menu/{access}/{choice}` 优先匹配，校验签发它的服务、会话和来源授权。飞牛服务从 `0.1.1` 起声明连接提示。[飞牛清单](../plugins/services/fntv/plugin.json)

插件是以服务账号运行的本机程序，具备该账号的文件和网络权限。进程隔离用于独立升级和故障恢复。安装前请确认发布者可信。宿主仅向新进程传入下面的运行参数，避免继承宿主的其他环境变量。

## 启动与控制

宿主为每次启动分配 Unix 套接字和随机令牌。插件以包根目录为工作目录，从 `TV_PLUGIN_ID`、`TV_PLUGIN_PROTOCOL`、`TV_PLUGIN_SOCKET`、`TV_HOST_SOCKET`、`TV_PLUGIN_TOKEN`、`TV_LOG_LEVEL` 读取参数。双向 HTTP 均使用单个 `Authorization: Bearer <令牌>` 头。套接字权限为 `0600`。宿主通过 stdin 管道保持连接，SDK 在 EOF 时退出。

| 宿主请求 | 成功响应或行为 |
| --- | --- |
| `GET /v1/handshake` | `{"id":"example-source","kind":"source","version":"1.0.0","protocol":1}`，必须与清单一致 |
| `POST /v1/configure` | 接收 `settings` 和 `network`，成功返回 204。网络提示字段为 `allowPrivate`、`maxConcurrent`、`timeoutMs`、`maxBodyBytes` |
| `GET /v1/health` | 返回 204 或 `{"status":"ready","message":"","uptime_ms":5000}` |
| `POST /v1/shutdown` | 返回 204 并退出 |

入口程序调用 `run_source(env!("CARGO_PKG_VERSION"), router)` 或 `run_service(env!("CARGO_PKG_VERSION"), router)`。SDK 提供上述控制接口。业务路由通过 `Extension<PluginContext>` 的 `id()` 和 `configuration()` 读取当前插件 ID 和配置，通过 `Extension<HostClient>` 回调宿主。

握手限时 10 秒，配置和健康检查每次限时 3 秒。宿主每秒检查退出状态，每 15 秒探测健康。进程退出或连续三次探测失败后，依次等待 1、5、30、120 秒重启。10 分钟内第五次故障会持久化为 `faulted`，管理员修复后可手工重启。新进程使用新的 `generation`、令牌和套接字。启用中的插件在升级和修改设置时先启动候选进程，通过握手、配置和健康检查后切换。

## 影视源

### 订阅解析

源插件定义订阅格式和来源校验规则。提供 `source.subscription_hint` 并实现 `POST /v1/source/subscriptions/parse` 后，插件在 `ready` 状态下显示“导入订阅”。省略该字段的旧版 v1 插件仍可装载已有实例，导入和刷新需升级至支持解析的版本。

宿主先确认所选插件和导入能力。管理员填写 URL 时，宿主按网络策略下载 UTF-8 文本，含重定向在内限时 15 秒。粘贴文本或选取文件时，直接使用提交的内容。两种输入的原文上限均为 4 MiB。宿主只向选中的插件发送 `ImportRequest`，其中 `content` 为原文。按上方示例清单约定的格式，插件会收到以下 JSON。

```json
{"content":"movies,电影频道,https://example.org/movies"}
```

插件返回 `ImportResponse`，其中 `sources` 是本次订阅的完整实例列表。解析请求限时 35 秒。实现时请考虑 JSON 转义带来的额外字节，例如在 Axum 中为解析路由单独配置 `DefaultBodyLimit`，再按 `content` 的实际字节数检查长度。[LunaTV 路由示例](../plugins/sources/lunatv/src/lib.rs)

```json
{
  "interval_seconds": 7200,
  "sources": [
    {
      "key": "movies",
      "name": "电影频道",
      "note": "",
      "disabled": false,
      "fields": {"api":"https://example.org/movies"}
    }
  ]
}
```

- 每份订阅最多 1000 个来源。`key` 与 `name` 必须非空，`key` 在订阅内唯一，最长 512 字节。保持 `key` 稳定可在刷新时延续影片、收藏和进度的关联。`source.instances` 默认为 `multiple`。`single` 限制该插件在全部订阅中最多有一个当前存在的来源。
- `note` 缺省为空，`disabled` 缺省为 `false`。上游停用状态和管理员的启停选择分别保存。插件应在无法解析时返回错误。成功返回空数组会将本订阅已有来源全部标为缺席。
- `fields` 是对象，只能包含 `source.fields` 中声明的键。宿主按清单检查类型和必填项，保存规范化实例。包含私密字段的配置通过 AES-256-GCM 加密，绑定到插件或来源 ID，密钥位于数据目录的 `plugin.key`。[备份和恢复](../README.md#升级备份和恢复)
- `interval_seconds` 按秒计，宿主将其限制在 300 至 604800 秒。每分钟检查到期的 URL 订阅，跳过插件未就绪或缺少解析能力的订阅。手动与定时刷新都调用原插件。提交前宿主复核插件进程代次，在同一个 SQLite 事务中更新订阅、来源与本次指定的使用范围。刷新失败时继续使用上次成功的实例配置。[导入实现](../src/catalog.rs)

### 旧订阅兼容

LunaTV 从 `0.2.0` 起提供订阅解析。插件识别包含 `api_site` 的 JSON 和 Base58 编码文本，按 `cache_time` 设置刷新间隔，省略或非正值时采用 7200 秒。插件将每个条目的键作为 `key`，把 `api` 和可选的 `detail` 写入 `fields`，将 `_comment` 映射到 `note`。旧条目的 `plugin` 可以省略，显式填写时必须与所选插件 ID 一致。混合配置请按源插件分别导入。[LunaTV 解析器](../plugins/sources/lunatv/src/subscription.rs)

数据库升级到 v8 时，宿主根据当前存在的来源推断订阅归属。所有来源都已缺席时改看历史来源，从未有来源的旧订阅沿用 `lunatv`。若用于判定的来源属于多个插件，订阅的 `plugin_id` 留空，已有来源与授权保留，刷新和覆盖导入暂停。管理员可按插件新建独立订阅。原镜像随附的插件需通过管理页装回相同 ID 的兼容版本。[迁移脚本](../migrations/0008.sql)

### 业务接口

以下均为 JSON POST。结构和可选字段见 [source.rs](../crates/tv-plugin-proto/src/source.rs)。

| 路径 | 请求字段 | 响应字段 |
| --- | --- | --- |
| `/v1/source/subscriptions/parse` | `content` | `interval_seconds, sources`，仅提供订阅解析的插件实现 |
| `/v1/source/instances/load` | `handle, settings` | `name, capabilities`，能力列表至少包含 `search` |
| `/v1/source/instances/unload` | `handle` | 空对象，重复卸载应成功 |
| `/v1/source/search` | `handle, query, page, page_size` | `items, total, has_more`，`items` 是作品数组 |
| `/v1/source/detail` | `handle, external_id` | `work, lines`，影片外部 ID 要与请求一致 |
| `/v1/source/playback` | `handle, work_external_id, line_key, episode_external_id` | `media`，包含 `url`、可选 `kind` 与 `expires_at` |

宿主按需装载实例。`handle` 仅标识一次装载，插件重启或实例配置变化后重新装载。作品至少要提供 `external_id`、`title` 和 `kind`（`Movie` 或 `TV`）。每部作品最多 30 条线路，每条线路最多 3000 集。每条线路提供 `key`、`name`、`episodes`。每集提供 `external_id`、`title`、从 1 开始的 `number` 以及可选的 `playback_url`。请保持名称与顺序稳定，以延续旧版的影片和单集身份。

单集的 `title` 参与主键计算。需要兼容旧标题时，可额外提供非空的 `display_title` 供展示和集号匹配。省略时宿主沿用 `title`。对于缺少标题的条目，请使用“未命名条目 1”等可辨识的占位名称，避免将线路内位置误作集号。

静态媒体可直接填写 `playback_url`。留空时宿主在播放或探测前取链。`expires_at` 是 Unix 毫秒时间戳，省略时默认缓存 30 分钟。v1 接受能直接请求的 HTTP/HTTPS 媒体 URL，`media.headers` 必须为空。宿主在入库和取链完成时复核来源配置及插件代次，播放时继续执行账号授权和全局禁止转发策略。

源插件通过 `HostClient::call_value("network/json", &json!({"url": url}))` 请求 `POST /v1/host/network/json`，响应是上游 JSON。宿主对每次重定向复查地址和私网限制，单次请求最多 15 秒、4 MiB。业务错误使用非 2xx 和 `{"error":{"code":"upstream","message":"上游暂不可用"}}`，消息中应去掉凭据和上游地址。

## 客户端服务

宿主按挂载点分发方法和路径，附带 `X-TV-Request-Id` 及 `X-TV-Method`。HEAD 通过 GET 传输，原方法保存在头中。原始查询、正文、Cookie、客户端认证和 Range 留在宿主。服务可直接返回普通 JSON，例如版本信息。涉及账号和播放时，按 [NativeAction](../crates/tv-plugin-proto/src/native.rs) 选择操作，调用 `POST /v1/host/native/execute`。

```json
{"request_id":"来自 X-TV-Request-Id 的值","action":{"operation":"item","id":"影片标识"}}
```

请求标识绑定当前进程和本次外部请求，只能消费一次。宿主根据原请求完成登录、检索、授权、进度或播放操作。普通元数据返回 `{"data":...}`，由服务渲染客户端 JSON。登录令牌、封面、媒体、私密响应和错误返回 `{"ticket":"..."}`。服务应回传状态 204 和 `X-TV-Deliver: <ticket>`，由宿主直接交付原响应。请求取消、超时或完成时清理未消费的票据。具体路由和响应示例见 [飞牛插件](../plugins/services/fntv/src/lib.rs)。

- `CatalogItem` 增加可选的 `season_number` 和 `watched`。缺省时飞牛显示第 1 季和未看。`watched` 表示当前账号手动设置的已看状态，独立于播放位置 `position`。飞牛列表以 `tags.watched` 的 `"1"` 和 `"0"` 筛选已看和未看。数据库 v9 新增 `fntv_watched` 表。[迁移脚本](../migrations/0009.sql)
- `POST /v/api/v1/person/list/{id}` 对应 `{"operation":"people","id":"条目标识"}`。宿主校验来源权限，按 `page`、`page_size` 返回 `PersonPage { people, total, offset }`，每页最多 200 人。每人含 `id`、`name` 和 `role`，角色为 `director` 或 `actor`。
- `CatalogItem.poster_id` 可能包含单张封面的临时凭证。插件应原样拼入 `/tv-poster/{poster_id}`。原生图片请求缺少登录头时，宿主复核签发服务、登录会话及来源权限。凭证自签发起有效一小时，退出登录后失效。
- 飞牛搜索按作品跨页去重。`POST /v/api/v1/item/list` 带 `q` 时，若上游仍有后续页，`total` 用于提示客户端继续翻页，读到末页后返回实际的去重总数。所有参与搜索的来源都失败时返回 HTTP 503。

飞牛插件用 `bitrate` 字段传递来源选择码，实际码率见媒体探测结果。播放期间刷新 `StreamList.choices` 时，宿主按已签发菜单的顺序返回仍可用的线路，并通过可选的 `SourceLine.selector` 提供原选择码。插件应优先使用该值，仅在字段缺省时调用 `selector(index)`，参数为从零开始的列表下标。移除失效线路后，客户端仍能用原选择码换源和上报进度。

`PlaybackMenu.selected` 是 `options` 中的下标。按 `direct_order` 生成直链列表时，由插件将它转换为所选项在直链列表中的位置。多来源 MP4 和禁止转发的 HLS 将起播项置于直链列表首位，各项沿用 `MenuOption.selector`。原生 HLS 的 `play/play` 返回本站相对路径，切到 MP4 时也沿用同一菜单的相对路径。

在禁止转发的情况下，宿主可能为 Runner 2 的当前 HLS 来源直接交付上游地址。插件按原样渲染本站菜单地址，直链菜单必须包含空对象 `header: {}`。起播或切源返回的 `play_link` 可省略 `header`。宿主仅在 HTTP 200、`code=0`、媒体请求头为空且地址精确匹配时，将选中项的 `url` 或 `play_link` 替换为上游地址。该映射只在本次请求内有效。播放器回传完整地址时，宿主按登录会话和地址哈希定位原菜单与播放记录。

## 管理接口

`/api/plugins` 和 `/api/subscriptions` 系列接口要求管理员登录，写请求使用 `X-TV-Request: 1` 并通过同源检查。`GET /api/plugins` 提供插件 ID、类型、版本、来源、状态、提示、字段定义和脱敏设置。`GET /api/plugins/index` 从 `TV_PLUGIN_INDEX` 指定的 URL 读取插件目录，默认读取 GitHub 最新稳定版的安装索引。目录尚未发布或不可用时，可直接提交下载地址或上传本地包。[默认索引](https://github.com/lengyuesky/tv-rust/releases/latest/download/index.json)

`GET /api/plugins/updates` 读取同一目录，返回 `{"updates":[...]}`。每项包含 `id,kind,expected_version,version,url,size,sha256`。宿主按 ID、类型和协议匹配本地安装的插件（含已停用的插件），按 SemVer 优先级选出高于当前版本的最高稳定版。网页逐项将返回值提交给预检接口，再用对应的令牌安装。携带 `expected_version` 时，宿主在下载前和预检完成前核对已装版本，提交安装时再次核对已装清单。

1. `POST /api/plugins/preview` 接收 `application/octet-stream` 包体或 JSON `{url,sha256?}`。从索引安装时同时提交 `id,kind,version,size,sha256`。宿主检查摘要、包大小、清单、本机入口和挂载冲突，返回预检结果及绑定登录会话的 `token`，有效期 600 秒。
2. `POST /api/plugins/install` 提交 `{"token":"..."}`。首次安装缺少必填设置时，先保存配置再启用。切换使用数据卷内的 `.staging`、`.change` 和 `.backup` 目录，重启时根据完成标记恢复中断的操作。
3. `PATCH /api/plugins/{id}/settings` 提交 `{"settings":{...}}`，省略的字段保留原值。管理接口只显示私密字段是否已设置。`POST /api/plugins/{id}/{enable|disable|restart|rollback}` 管理进程和本地版本，`DELETE /api/plugins/{id}` 卸载本地包。卸载保留设置、订阅、授权和观看记录，重新安装同 ID 的兼容版本后可继续使用。

### 订阅与来源管理

`GET /api/subscriptions` 返回 `importers`、`subscriptions` 和 `sources`。`importers` 仅列出可导入订阅的已就绪源插件，每项含 `id`、`name` 和 `hint`。订阅和来源均带 `plugin_id`，来源另带 `plugin_ready`。以下请求通过 `POST /api/subscriptions` 交给示例插件导入，成功返回 `{"id":"订阅 ID"}`。

```json
{
  "plugin_id": "example-source",
  "name": "家庭影院",
  "content": "movies,电影频道,https://example.org/movies",
  "usage": {"mode":"admins"}
}
```

- 新建时必须指定 `plugin_id` 和名称，输入可选 `content` 或 `url`，非空 `url` 优先。漏选、选择已就绪的服务插件或选择未声明导入能力的源插件时返回 400。指定的插件未安装、已停用或未就绪时返回 503。这些检查在下载订阅前执行。
- 更新已有订阅时在同一请求中提供 `id`，宿主沿用原插件，尝试更换插件返回 400。`POST /api/subscriptions/{id}/refresh` 按已保存的 URL 刷新。文本订阅可通过提交原 `id` 和新内容更新。
- `PATCH /api/subscriptions/{id}` 提交 `{"usage":{"mode":"selected","user_ids":["成员 ID"]}}`，也可用 `all` 或 `admins` 并省略成员列表。新订阅默认所有用户可用。更新时省略 `usage` 沿用原授权。`DELETE /api/subscriptions/{id}` 移除订阅，保留个人收藏和进度。
- `PATCH /api/sources/{id}` 提交 `{"enabled":false}` 可停用单个来源。已登录用户可通过 `GET /api/sources` 查看本人有权使用的活跃来源，通过 `GET /api/me` 的 `services` 查看已就绪的客户端服务、挂载路径及连接提示。

## 独立打包和发布

在仓库根目录执行以下命令，校验清单与各插件的 Cargo 版本，并生成适用于本机系统和架构的独立安装包。`--local` 支持 macOS 和 Linux 的 ARM64、AMD64 平台。请在宿主所在的平台使用相应的安装包。

```sh
node scripts/package-plugins.mjs --check
cargo build --locked --workspace --bins
node scripts/package-plugins.mjs --local target/debug target/plugin-packages
```

Linux 双架构发布使用 Docker 的 `plugin-binaries` 构建目标。打包脚本按各插件清单中的版本生成 `tv-plugin-<id>-<version>.tar.gz` 和 `SHA256SUMS`。离线安装时省略最后的下载前缀。发布在线目录时把示例下载前缀换成安装包最终可访问的地址，脚本会额外生成包含下载地址、大小和摘要的 `index.json`。仓库中的 `plugins/index.json` 用于校验插件列表。[插件列表](../plugins/index.json) · [打包脚本](../scripts/package-plugins.mjs)

```sh
docker buildx build --target plugin-binaries --platform linux/amd64 --output type=local,dest=target/plugin-bin/linux-amd64 .
docker buildx build --target plugin-binaries --platform linux/arm64 --output type=local,dest=target/plugin-bin/linux-arm64 .
node scripts/package-plugins.mjs target/plugin-bin target/plugin-release https://example.org/downloads/plugins-v1.0.0/
```

推送 `main` 后，工作流用独立插件包验证纯宿主的安装、导入和卸载流程，并发布宿主镜像。稳定标签 `plugins-vX.Y.Z` 单独发布插件包、索引和校验文件。稳定宿主标签 `vX.Y.Z` 也会在镜像发布成功后附上这些文件。插件包版本取自各自的清单。[发布工作流](../.github/workflows/check.yml)
