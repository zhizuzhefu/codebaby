# 过程包规范（codebaby.process/1）

> `codebaby guide process` · 怎么开启录屏、前置条件、常见问题见 `codebaby guide video`

录屏开启时（`codebaby.json` 的 `video.mode` 或 `--video`），`run` / `workflow` / `verify` 在本次运行的证据目录下产出一个**过程包**：
真实录屏、统一时间轴、可读日志、字幕、关键帧与清单。本文是过程包的规范，面向读包的程序、自动化测试与 AI。

- 关键词 **MUST** / **MUST NOT** / **SHOULD** / **SHOULD NOT** / **MAY** 按 RFC 2119 理解。「写方」指生成过程包的 codebaby，「读方」指读包的任何程序、测试或 AI。
- 机器可校验的部分以 JSON Schema（draft-07）为准，随仓库发布：
  - `docs/schema/process-trace.schema.json`：`trace.jsonl` 的每一行
  - `docs/schema/process-manifest.schema.json`：`manifest.json`
  - `docs/schema/process-analysis.schema.json`：外部 AI 的分析结果（`codebaby.process-analysis/1`，见第 9 节）
- 写方的数据结构与 schema 由测试保持一致（schema 的字段集合 = 写方可能输出的字段集合，已知枚举取值 = 写方的取值）。本文与 schema 不一致时以 schema 为准，并修正本文。
- codebaby 不调用任何大模型：过程包只是数据，分析由外部完成。

## 1. 包目录与文件

位置：本次运行证据目录下的 `process/`——写历史的运行为 `.codebaby/runs/<运行ID>/process/`，`--no-history` 时为 `.codebaby/scratch/<运行ID>/process/`。
录屏关闭（有效模式为 `off`，缺省）时写方 **MUST NOT** 创建 `process/`。过程包随证据目录一起被历史清理删除。

| 文件 | 何时存在（完整包） | 内容 |
|---|---|---|
| `trace.jsonl` | 总是 | 统一时间轴，机器可读的**唯一事实源**（第 4 节） |
| `manifest.json` | 总是 | 格式版本、运行信息、录制参数、段、缺口、遮挡、打码区域、涂黑区间、关键帧概况（第 5 节） |
| `process.md` | 总是 | 由 trace 与 manifest 渲染的可读日志（派生物，第 8 节） |
| `steps.vtt` | 总是 | WebVTT 字幕，每个录到的步骤一条（派生物，第 8 节） |
| `ANALYZE.md` | 总是 | 给外部 AI 的分析说明，codebaby 内置的模板（第 9 节） |
| `keyframes/` | 总是（可以为空） | 从**打码、涂黑后**的成片抽取的 JPEG 帧，不取自涂黑区间（第 8 节） |
| `process.mp4` | `manifest.video.file` 非 null 时 | 真实屏幕录像（H.264、`yuv420p`、MP4，`moov` 完整），secret 区域已打码，Web 用例之外与被遮挡的时段已整帧涂黑 |

- **完整性**：写方 **MUST** 在其他文件都写完之后最后写 `manifest.json`，并以「写临时文件 + 改名」原子落盘；`manifest.json` 存在即表示包已完整。`process/` 下没有 `manifest.json` 的是**不完整包**（例如运行被强制中断、来不及写包，目录里可能只剩已打码、涂黑的 `process.mp4` 或为空；未经这一遍后处理的录像此时已被删除）。读方 **MUST** 把它当作不完整包处理：**MUST NOT** 报格式错误，也 **MUST NOT** 按本规范解读其中视频的时间。
- 包内一切路径（`manifest.video.file`、`segments[].file`、step 行的 `screenshot` / `keyframes`、`manifest.keyframes.scene[].file`）**MUST** 相对 `process/`，用 `/` 分隔。`screenshot` 可以用 `../` 指向同一证据目录下的用例截图；读方 **MUST NOT** 跟随解析到证据目录之外的路径。
- 文件名在本主版本内固定，`manifest.files` 再给一遍；读方 **SHOULD** 以 manifest 为准。
- `.recording.mp4` 是录制中的中间文件：正常收尾（含一次 Ctrl-C 的收尾）后写方 **MUST NOT** 留下它。收尾期间再次收到中断信号时写方立即退出，但尚未完成打码 / 涂黑时 **MUST** 先删除它（录制总是早于第一个用例开始，开头总要涂黑，所以录制开始后任何时刻都需要后处理）。读方 **MUST** 忽略它，也 **MUST** 忽略 `process/` 里其他不认识的文件。
- 文本文件为 UTF-8（无 BOM）。`trace.jsonl` 每行一个 JSON 对象，行间以 LF 分隔，末尾可以有一个换行；`manifest.json` 是一个 JSON 对象。
- 过程包含屏幕画面，属于敏感产物：把视频或关键帧交给外部模型分析前，读方 **SHOULD** 确认该模型服务在团队的数据许可范围内。

## 2. 版本与演进

格式串形如 `codebaby.process/<主版本>`，本文为 `codebaby.process/1`。它出现在 `manifest.format` 与 trace 首行的 `format`，二者 **MUST** 相同。

**读方**

- **MUST** 先读 `format`；主版本不认识时 **MUST** 拒绝读取并说明版本，不得猜测字段含义。
- **MUST** 忽略任何对象里不认识的字段（schema 不封闭对象，就是为了让 v1 的 schema 也能校验同一主版本后来写出的包）。
- 对**开放枚举**遇到不认识的取值时 **MUST** 忽略该取值所在的属性（当作「本版本不提供这项信息」），**MUST NOT** 报错或拒绝整个包。开放枚举只有这五个：
  - `side`（trace 的 case / step 行、`segments[].side`）：未知端的事件照常按时间轴读，只是不知道是哪一端
  - `segments[].recorder`：只用于展示
  - `segments[].alignment.method`：`anchor_wall_ms` 的换算公式不随方法改变，未知方法照常换算
  - `segments[].capture.kind`：未知 `kind` 的几何整体忽略（等同 `capture` 为 null）
  - `blackouts[].reason`：未知原因的涂黑区间照常当作「这段画面已涂黑」，只是不知道原因
- **封闭枚举**的取值在本主版本内固定，读方 **MAY** 对未知取值报错：trace 的 `type`（`run` / `case` / `step`）、`status`、`video.mode`、`video.removed_reason`、`occlusions[].kind`，以及分析结果的 `category`、`severity`、`verdict`。
- 遇到本主版本后来新增、而当前包里缺失的字段时，**MUST** 按「写这个包的版本不提供该信息」处理，不得报错。

**写方**

- **MUST** 输出本版本定义的每一个字段：可空字段写 `null`，**MUST NOT** 省略键。数组没有元素时写 `[]`。
- 同一主版本内 **MAY**：新增字段（新字段 **MUST NOT** 加入 schema 的 `required`，旧包里它就是缺失的）；给开放枚举新增取值；给 `capture` 新增 `kind`；调整 `notes`、`detail`、`reason` 等自由文本的措辞。
- 同一主版本内 **MUST NOT**：删除或改名字段；改变字段类型或可空性（不可空改为可空也算）；改变字段语义、单位或时间零点；给封闭枚举新增取值；新增 trace 行类型；改变已有 `kind` 取值的字段语义。
- 需要以上任一变更时 **MUST** 升主版本为 `codebaby.process/2`，同步更新三份 schema 的 `format` 常量、本文与 `ANALYZE.md` 模板。

`codebaby.process-analysis/<主版本>` 独立演进，规则相同。

## 3. 时间语义

- **墙钟**：`wall_ms`、`*_wall_ms` 都是运行 codebaby 的这台机器的系统时钟，Unix 毫秒（UTC 纪元）。同一次运行的所有事件共用这一条时间轴。读方 **SHOULD NOT** 跨机器比较墙钟。
- **视频时间**：`video_ms` 是该事件在段文件（`segments[segment].file`）时间轴上的毫秒位置，0 = 文件第一帧。换算：

  `video_ms = wall_ms − segments[segment].anchor_wall_ms`，仅当结果落在该段的 `[start_ms, end_ms]`（闭区间）内才有值。

  `anchor_wall_ms` 是按该段的换算关系外推到文件时间 0 的墙钟；以后多段拼进同一文件时公式不变。
- **`null` 的含义**：`video_ms` 为 null 表示该时刻不在任何段内——录制开始前、停止后、录制没有启动、或落在录制缺口里。`video_ms` 与 `segment` **MUST** 同为 null 或同为非 null。
- **`estimated`**（按行类型分别定义）：
  - **step 行**：`false` 表示 `wall_ms` 来自录制期间登记的时钟——该用例进入步骤循环时登记的墙钟 + 运行历史里该步的 `atMs`；`true` 表示所属用例没有登记录制时钟（非 Web 端、或 Web 用例没进入步骤循环），`wall_ms` = 所属 case 行的 `wall_ms` + `atMs`，其中含浏览器 / 设备准备时间，可能偏差数百毫秒到数秒。读方 **SHOULD NOT** 用 `estimated: true` 的 step 时间做帧级定位。
  - **case 行**：`wall_ms` **恒为** 用例结束时刻 − `duration_ms`（含浏览器冷启动等准备时间），是实测值，不是估算；`estimated` 只表示**该用例没有登记录制时钟**（即它的 step 行是 `estimated: true`）。`estimated: true` 的 case 行（如 API 用例）时间照样准确。
- **case 行与画面**：录制在第一个 Web 用例的窗口摆好后才开始，所以第一个 Web 用例的 case 行通常 `video_ms` 为 null、`recorded` 为 false；判断画面以 step 行为准。
- **对齐误差**：`segments[].alignment.error_ms` 是该段 `video_ms` 的误差上界（毫秒，已含一帧时长），null 表示无法估计。读方按时间找画面时 **SHOULD** 把窗口前后各放宽 `error_ms`。方法 `stop_minus_duration`：零点 = 发出停止指令的墙钟 − 成片时长（由 MP4 `mvhd` 解析）；误差 = 它与「首帧就绪墙钟 − 首个进度块的输出时间」两个零点估计之差 + 一帧。这是**保守上界**：真机按画面切换点反推，`stop_minus_duration` 零点与真实零点的偏差在一帧量级，`error_ms` 主要反映后一种估计自身的偏差，通常明显大于实际误差；读方 **MAY** 把它当作放宽窗口的上限，不应当作实际误差。方法 `first_progress`：录制进程在停止指令之前已经退出（如终端 Ctrl-C 同时送到了录制进程），或停止指令没让它停下、升级到了信号，此时停止时刻不代表收尾时刻，零点改取「首帧就绪墙钟 − 首个进度块的输出时间」，`error_ms` **MUST** 为 null。
- **与运行历史一致**：运行历史 JSON（`.codebaby/runs/<运行ID>.json`）里 Web 步骤的 `videoMs` **MUST** 等于 trace 对应 step 行的 `video_ms`。
- **单位与格式**：trace 与 manifest 里的时间一律整数毫秒。`process.md` 写 `mm:ss.SSS`（分钟至少两位、不封顶，如 `61:01.005`），null 写 `—`；`steps.vtt` 写 `hh:mm:ss.mmm`。

## 4. trace.jsonl

- 第 N 行（从 1 数）的 `seq` **MUST** 等于 N − 1。首行且只有首行是 `run`。
- 其余行按 `wall_ms` 非递减排列；`wall_ms` 相同时保持生成顺序，case 行先于它的 step 行。读方 **MUST** 用 `case` / `step` 字段关联，**MUST NOT** 依赖行的相对位置。
- 本次运行报告里的每个用例恰好一条 case 行；界面用例（Web / 移动端 / 桌面端 / 远程桌面）的每一步恰好一条 step 行，条数等于该用例运行历史里的步骤数。

**run 行**（运行头）

| 字段 | 类型 | 语义 |
|---|---|---|
| `type` | `"run"` | 行类型 |
| `seq` | 0 | 行序号 |
| `format` | 字符串 | 过程包格式，本版本为 `codebaby.process/1` |
| `run_id` | 字符串 | 运行 ID，等于 `manifest.run.id` |
| `codebaby_version` | 字符串 | 生成该包的 codebaby 版本 |
| `env` | 字符串 | 环境名 |
| `command` | 字符串 | 等价命令行（已打码） |
| `source` | 字符串 | 发起来源（如 `cli`），只用于展示 |
| `started_wall_ms` / `finished_wall_ms` | 整数 | 运行开始 / 结束墙钟 |
| `cancelled` | 布尔 | 运行是否被取消或中断 |

**case 行与 step 行的共同字段**

| 字段 | 类型 | 语义 |
|---|---|---|
| `type` | `"case"` / `"step"` | 行类型 |
| `seq` | 整数 ≥ 1 | 行序号 |
| `side` | 字符串（开放枚举） | 端，由用例协议映射：`web`、`android`、`desktop`、`vnc`、`http`、`grpc`、`ws`、`exec` |
| `recorded` | 布尔 | 画面里能看到该事件：该端有录制器 **且** `video_ms` 非 null **且** 不在录制缺口内。第一期只有 `web` 有录制器 |
| `case` | 整数 ≥ 0 | 用例在本次运行结果里的下标；step 行指向所属用例 |
| `status` | `passed` / `failed` / `skipped` | 结论（codebaby 的判定） |
| `wall_ms` | 整数 | 开始墙钟（第 3 节） |
| `duration_ms` | 整数 | 持续毫秒数 |
| `estimated` | 布尔 | 时间是否为估算（第 3 节） |
| `video_ms` | 整数或 null | 视频时间（第 3 节） |
| `segment` | 整数或 null | 所在段，`manifest.segments` 的下标 |
| `detail` | 字符串或 null | case 行：错误或首个失败断言；step 行：失败原因或补充说明（已打码） |

`recorded: false` 而 `video_ms` 非 null 的事件（如 API 用例）表示它发生时视频在录，但画面里看不到这一端的操作（不在 Web 用例区间内，画面已整帧涂黑，见 `manifest.blackouts`）。

**case 行另有**

| 字段 | 类型 | 语义 |
|---|---|---|
| `file` | 字符串 | 用例文件（相对项目根） |
| `name` | 字符串 | 用例名 |
| `request` | 对象或 null | 请求摘要 `{method, url, body, truncated}`；该用例没有请求时整体为 null |
| `response` | 对象或 null | 响应摘要 `{status, status_text, body, truncated}`；没有响应时整体为 null |

- `request.method`：请求方法（HTTP 方法、gRPC 方法等）；`request.url`：请求地址（已打码）。
- `response.status`：状态码；`response.status_text`：状态文本，没有为 null。
- `body`：请求 / 响应体，**先打码再**截取前 1000 个字符（第 6 节）；没有或为空时为 null（不写空字符串）；`truncated` 表示是否被截断。
- 摘要是否存在只取决于该用例是否有请求 / 响应记录，写方 **MUST NOT** 按协议或状态码推断。

**step 行另有**

| 字段 | 类型 | 语义 |
|---|---|---|
| `step` | 整数 ≥ 0 | 步号（运行历史里该步的 `index`） |
| `action` | 字符串 | 动作键：`goto`、`click`、`fill` … |
| `title` | 字符串 | 步骤标题（已打码） |
| `screenshot` | 字符串或 null | 该步截图（相对 `process/`，如 `../web-登录/03-click.jpg`）；没有为 null |
| `keyframes` | 字符串数组 | 挂在该步上的关键帧（相对 `process/`，文件名格式与取时间的方法见第 8 节）；数组顺序不保证按时间，要按时间排序请解析文件名前缀；没有为 `[]` |
| `occluded` | 布尔 | 该步时间段与任一遮挡区间重叠 |
| `masked` | 布尔 | 该步时间段与任一打码区间重叠 |

示例（一次运行：一个 Web 用例两步，一个 API 用例）：

```jsonl
{"type":"run","seq":0,"format":"codebaby.process/1","run_id":"1797300000000-cli-4242","codebaby_version":"0.6.1","env":"dev","command":"codebaby run --video=always collections","source":"cli","started_wall_ms":1797300000000,"finished_wall_ms":1797300005500,"cancelled":false}
{"type":"case","seq":1,"side":"web","recorded":false,"case":0,"file":"collections/web/登录.json","name":"登录","status":"passed","wall_ms":1797300000400,"duration_ms":4200,"estimated":false,"video_ms":null,"segment":null,"detail":null,"request":null,"response":null}
{"type":"step","seq":2,"side":"web","recorded":true,"case":0,"step":0,"action":"fill","title":"填写 密码 ****","status":"passed","wall_ms":1797300001500,"duration_ms":200,"estimated":false,"video_ms":300,"segment":0,"detail":null,"screenshot":"../web-登录/00-fill.jpg","keyframes":[],"occluded":false,"masked":true}
{"type":"step","seq":3,"side":"web","recorded":true,"case":0,"step":1,"action":"click","title":"点击 保存","status":"passed","wall_ms":1797300003200,"duration_ms":300,"estimated":false,"video_ms":2000,"segment":0,"detail":null,"screenshot":"../web-登录/01-click.jpg","keyframes":["keyframes/00002000-c0-s1-start.jpg","keyframes/00002300-c0-s1-end.jpg","keyframes/00002200-scene.jpg"],"occluded":false,"masked":true}
{"type":"case","seq":4,"side":"http","recorded":false,"case":1,"file":"collections/api/下单.json","name":"下单","status":"passed","wall_ms":1797300004900,"duration_ms":80,"estimated":true,"video_ms":3700,"segment":0,"detail":null,"request":{"method":"POST","url":"https://example.com/api/orders","body":"{\"token\":\"****\",\"sku\":\"A1\"}","truncated":false},"response":{"status":201,"status_text":"Created","body":"{\"id\":42}","truncated":false}}
```

## 5. manifest.json

**顶层**：`format`（同 trace）、`codebaby_version`、`run`、`result`、`video`、`segments`、`gaps`、`occlusions`、`masks`、`blackouts`、`keyframes`、`notes`、`files`。除 `blackouts` 外全部必有；`blackouts` 是同一主版本内新增的字段（0.7.1 起写出，0.7.0 写出的包没有该键，读方按「该包不提供涂黑信息」处理），写方 **MUST** 输出（没有涂黑区间时为 `[]`）。

**`run`**：`id`、`env`、`command`、`source`、`started_wall_ms`、`finished_wall_ms`、`cancelled` 与 trace 首行的同名（`id` 对应 `run_id`）字段 **MUST** 相等。`git` 为 `{commit, branch, dirty}`，不在 git 仓库内时整体为 null；其中每项取不到时为 null（如分离头指针时 `branch` 为 null）。

**`result`**：`total` / `passed` / `failed` / `skipped` 为本次运行的用例计数；`run_passed` = 没有失败、没有被阻断、没有取消。

**`video`**

| 字段 | 语义 |
|---|---|
| `mode` | 本次的有效录屏模式：`always` / `failed`（写包时不会是 `off`） |
| `file` | 成片文件（`process.mp4`）；没有成片时为 null |
| `removed_reason` | 没有成片的原因；有成片时为 null。取值见下表 |
| `duration_ms` | 成片时长（毫秒）；没有成片时为 null |

`file` 与 `removed_reason` **MUST** 恰有一个为 null。多个原因同时成立时，写方 **MUST** 按下表从上到下取第一个成立的：

| `removed_reason` | 含义 |
|---|---|
| `no_web_cases` | 本次运行没有 Web 用例，没有启动录制 |
| `not_started` | 录制没有启动成功（见 `gaps`） |
| `interrupted` | 运行被取消，在宽限内完成了写包但来不及打码 / 涂黑，已删除视频（来不及写包的情况见第 1 节「不完整包」） |
| `incomplete` | 录像文件没有正常收尾（无法解析时长），已删除 |
| `mask_failed` | 打码 / 涂黑失败：宁可没有视频也不留未经处理的成片 |
| `all_passed` | `mode` 为 `failed` 且运行通过：删除视频、不抽关键帧，其余文件保留 |

**`segments[]`**：一段连续视频。第一期至多一段：`side = "web"`、`recorder = "ffmpeg-avfoundation"`。

| 字段 | 语义 |
|---|---|
| `index` | 段下标，等于它在数组里的位置 |
| `side` | 该段录的是哪一端（开放枚举） |
| `recorder` | 录制器标识（开放枚举），只用于展示 |
| `file` | 该段所在的视频文件；视频被删除时为 null（`video_ms` 仍按该段换算，只是没有文件可看） |
| `start_ms` / `end_ms` | 该段在文件时间轴上的起止（毫秒，闭区间） |
| `anchor_wall_ms` | 文件时间 0 对应的墙钟（第 3 节） |
| `fps` / `width` / `height` | 帧率、成片宽高（像素） |
| `encoder` | 编码器（如 `h264_videotoolbox`、`libx264`） |
| `capture` | 与录制方式相关的几何，按 `kind` 区分；该段没有对应几何时为 null |
| `alignment` | `{method, error_ms}`：对齐方法（开放枚举，已知 `stop_minus_duration` / `first_progress`）与误差上界（第 3 节） |

`capture` 的已知 `kind`：

- `screen_window`（本机屏幕上一个浏览器窗口的页面内容区，裁剪录制）：
  - `screen`：`{device_index, name, scale}`——ffmpeg avfoundation 的屏幕设备序号与设备名（如 `Capture screen 0`），`scale` = 物理像素 / 屏幕点
  - `window_pt`：`{x, y, w, h}`，录制开始时的浏览器窗口外框（屏幕点，主显示器左上为原点，含标签栏、地址栏）。**不是**录制区域，只用来检测录制期间窗口是否移动或改变尺寸
  - `content_origin_pt`：`{x, y}`，页面内容区（视口）左上角（屏幕点），即录制区域的原点
  - `crop_px`：`{x, y, w, h}`，录制区域在屏幕物理像素上的矩形：页面内容区（视口），**不含**标签栏和地址栏；原点 = `content_origin_pt` × `scale`，宽高 = 视口宽高 × `scale`（与显示器求交，各值向下取偶数）。成片由它缩放到 `width × height`，`masks[].rect_px` 与遮挡判定都以它为准

**`gaps[]`**：录制缺口（启动失败、中途意外退出）。`segment`（所在段，没有段时为 null）、`start_wall_ms` / `end_wall_ms`（墙钟起止）、`video_start_ms` / `video_end_ms`（能换算到视频时间时给出，否则为 null）、`reason`（原因，含 ffmpeg 报错末尾若干行，已打码且去掉了证据目录的绝对路径前缀）。缺口不改变任何用例的结论；缺口内的步骤 `video_ms` 为 null、`recorded` 为 false。录制中途退出后本次运行不再重启录制。

**`occlusions[]`**：录制区域不可见的区间，只在 Web 用例进行中采样（约每 250 ms 一次，连续同类合并）。`segment`、`start_ms` / `end_ms`（视频时间）、`kind`、`by`：

| `kind` | 含义 | `by` |
|---|---|---|
| `occluded` | 其他应用的窗口与录制区域（页面内容区）相交且在 Chrome 之上 | 遮挡者的**应用名**（去重；不记窗口标题） |
| `not_frontmost` | Chrome 不是最前面的应用 | `[]` |
| `missing` | 找不到 Chrome 窗口 | `[]` |

**`masks[]`**：视频里的打码区域（第 6 节）。`segment`、`case`（用例下标）、`step`（触发打码的步号）、`start_ms` / `end_ms`（视频时间）、`rect_px`（`{x, y, w, h}`，成片像素坐标，原点是页面内容区左上角）。

**`blackouts[]`**：成片里整帧涂黑的区间（第 6 节「视频出口」）。`segment`、`start_ms` / `end_ms`（视频时间，闭区间，已裁到段内）、`reason`（开放枚举）：

| `reason` | 含义 |
|---|---|
| `outside_case` | 不在任何 Web 用例区间（该用例进入步骤循环到步骤循环结束）内：第一个用例开始前、用例之间、最后一个用例结束后 |
| `occluded` | `occlusions[]` 里 `kind` 为 `occluded` 的区间（画面是遮挡者） |
| `missing` | `occlusions[]` 里 `kind` 为 `missing` 的区间 |

- `not_frontmost` 不涂黑：Chrome 仍在录制区域的最上层，画面仍是被测页面。
- 每个区间两端各外扩一帧时长 + 该段 `alignment.error_ms`（null 按 1000 ms），与打码时间窗同一保守口径；`occluded` / `missing` 再各外扩一个采样周期（250 ms：采样记下的起止比遮挡者实际入画 / 离开最多晚一个周期）；同一 `reason` 内重叠或相接的合并，不同 `reason` 的区间 **MAY** 重叠。按 `start_ms` 升序。
- 涂黑区间内的画面 **MUST NOT** 当作被测页面的证据：读方遇到时只能说明「该段画面已按隐私规则涂黑」。落在涂黑区间内的 step 行 `video_ms` 照常给出（时间轴不变），是否涂黑以本字段为准。

**`keyframes`**：`count`（`keyframes/` 下的帧总数）、`limit`（上限，300）、`scene_threshold`（场景变化阈值）、`truncated`（是否因上限截断）、`skipped_reason`（没有抽帧的原因，自由文本；抽了为 null）、`scene[]`（没有挂到任何步骤上的场景帧 `{video_ms, file}`）。

**`notes[]`**：给人看的提示（残余风险、用例视口与录制窗口不同、窗口被屏幕限制等），自由文本，读方 **MUST NOT** 解析其措辞。

**`files`**：包内文件名 `trace`、`markdown`、`subtitles`、`analyze`、`keyframes_dir`。

示例（与第 4 节的 trace 是同一次运行；外层花括号省略）：

```json fragment
"format": "codebaby.process/1",
"codebaby_version": "0.6.1",
"run": {
  "id": "1797300000000-cli-4242", "env": "dev", "command": "codebaby run --video=always collections",
  "source": "cli", "started_wall_ms": 1797300000000, "finished_wall_ms": 1797300005500, "cancelled": false,
  "git": { "commit": "3f2a9c1", "branch": "main", "dirty": false }
},
"result": { "total": 2, "passed": 2, "failed": 0, "skipped": 0, "run_passed": true },
"video": { "mode": "always", "file": "process.mp4", "removed_reason": null, "duration_ms": 4100 },
"segments": [
  {
    "index": 0, "side": "web", "recorder": "ffmpeg-avfoundation", "file": "process.mp4",
    "start_ms": 0, "end_ms": 4100, "anchor_wall_ms": 1797300001200,
    "fps": 10, "width": 1280, "height": 800, "encoder": "h264_videotoolbox",
    "capture": {
      "kind": "screen_window",
      "screen": { "device_index": 1, "name": "Capture screen 0", "scale": 2.0 },
      "window_pt": { "x": 0, "y": 33, "w": 1280, "h": 887 },
      "content_origin_pt": { "x": 0, "y": 120 },
      "crop_px": { "x": 0, "y": 240, "w": 2560, "h": 1600 }
    },
    "alignment": { "method": "stop_minus_duration", "error_ms": 140 }
  }
],
"gaps": [],
"occlusions": [ { "segment": 0, "start_ms": 1000, "end_ms": 1250, "kind": "occluded", "by": ["备忘录"] } ],
"masks": [ { "segment": 0, "case": 0, "step": 0, "start_ms": 0, "end_ms": 3840, "rect_px": { "x": 412, "y": 380, "w": 332, "h": 52 } } ],
"blackouts": [
  { "segment": 0, "start_ms": 0, "end_ms": 540, "reason": "outside_case" },
  { "segment": 0, "start_ms": 510, "end_ms": 1740, "reason": "occluded" },
  { "segment": 0, "start_ms": 3060, "end_ms": 4100, "reason": "outside_case" }
],
"keyframes": {
  "count": 4, "limit": 300, "scene_threshold": 0.02, "truncated": false, "skipped_reason": null,
  "scene": [ { "video_ms": 2700, "file": "keyframes/00002700-scene.jpg" } ]
},
"notes": ["页面在别处回显 secret 值时，视频里仍可能看见"],
"files": { "trace": "trace.jsonl", "markdown": "process.md", "subtitles": "steps.vtt", "analyze": "ANALYZE.md", "keyframes_dir": "keyframes" }
```

## 6. 打码

**文本出口**（`trace.jsonl`、`process.md`、`steps.vtt`、`manifest.json`，含 `notes` 与 `gaps[].reason`）：

- 数据源 **MUST** 是导出层打码后的运行报告（比运行历史更严）。
- 每次打码 **MUST** 先把 secret 变量值整体替换为 `****`，**再**替换运行中收集到的凭据（如 `Authorization` 头里的令牌）。
- **顺序 MUST**：先对**原始值**打码——trace 事件与 manifest 值树里的每个原始字符串（标题、请求 / 响应体、地址、错误、备注、缺口原因等）；**然后**才做任何会改变字符串的变换：截取前 1000 个字符、md 表格的 `|` 与换行转义、VTT 的 `&` / `<` / `>` 转义与去掉 `-->`、渲染。任何变换都 **MUST NOT** 发生在首次打码之前（截断会把 secret 切成片段，转义会把它改写成变体，之后都无法整串匹配）。
- 渲染后的 `process.md` / `steps.vtt` 全文 **MUST** 再整体打码一次作为兜底。
- 读方 **MUST** 把 `****` 当作脱敏标记，不是真实取值。

**视频出口**（`process.mp4` 与 `keyframes/`）：

- 触发：Web 用例里 `fill` / `select` 步骤的目标是密码框，或填入 / 选择的值含任一 secret 变量值。两种步骤用同一个判定、同一套元素登记。
- 源头不渲染：录屏期间向这类输入框 `fill` 之前，写方 **MUST** 先让它按圆点绘制文字（Web：在元素自身上设内联 `-webkit-text-security: disc`，不受页面 CSP 的 `style-src` 限制，Shadow DOM 里的元素同样生效），并读回计算样式确认已生效；确认不了 **MUST** 视同没有保护，删除视频（`mask_failed`）。密码框同样施加（浏览器本身已按圆点显示），以便统一登记与跟踪。`select` 的选中项不是文本输入，只登记位置。明文从一开始就不出现在屏幕上；下面的黑框是第二层。
- 位置跟踪：登记过的元素按登记时拿到的元素本身（不是按文档级查询）在其后每一步结束时重新测量，浏览器窗口外框（`window_pt`）移动也要换算；每出现一个新位置，写方 **MUST** 按它的时间窗追加一条 `masks[]`（同一 `case` / `step`）。元素所在的文档已被替换（跳转）或标签页已关闭时不再绘制，不必追加。位置无法界定（测量失败、找不到已登记的元素、元素在同一文档里被移出——页面可能重建了输入框而新节点不带保护、圆点保护被页面去掉、元素在 iframe 里、窗口位移无法换算）时 **MUST** 删除视频，`removed_reason` 为 `mask_failed`。
- 区域：该步定位到的元素矩形，从页面视口坐标换算到屏幕点、再到物理像素、再到成片像素，四周外扩 6 px 后裁到画面内；登记在 `masks[].rect_px`。
- 时间窗：从该步开始前到该用例结束后，两端各外扩 300 ms + 该段 `alignment.error_ms` + 一帧时长（`error_ms` 为 null 时按 1000 ms 计），以吸收对齐误差；登记在 `masks[].start_ms` / `end_ms`（裁到段内）。
- 写方 **MUST** 用实心黑框覆盖该区域重新编码出成片，关键帧 **MUST** 从打码后的成片抽取。对应 step 行 `masked: true`。
- 整帧涂黑（只保留被测页面画面）：不在任何 Web 用例区间内的时段（开头、用例之间、结尾），以及被遮挡（`occluded`）、找不到窗口（`missing`）的时段，写方 **MUST** 在打码的同一遍重新编码里整帧涂黑，登记在 `blackouts[]`；成片的时长、帧率、尺寸与时间轴不变。录制总是早于第一个用例开始，所以每段录像都有涂黑区间，**MUST** 经这一遍后处理才能成为成片，不得把原始录像直接改名保留。
- 关键帧 **MUST NOT** 取自涂黑区间：落在涂黑区间内（两端各放宽一帧）的步骤帧不抽（该步 `keyframes` 里没有它，两帧都涂黑时为 `[]`），场景帧丢弃。
- 打码 / 涂黑失败，或运行被中断来不及完成时，写方 **MUST** 删除视频（不留未经处理的成片），`video.removed_reason` 为 `mask_failed` / `interrupted`。

**残余风险**（写方 **SHOULD** 在 `notes` 里提示）：页面在别处回显该值、`select` 选中项含敏感值（只有黑框与位置跟踪，没有圆点保护）、或敏感信息不是经 secret 变量输入时，视频里仍可能看见；浏览器自身的信息栏 / 下载栏 / 查找栏让内容区位移而窗口外框不变时，新位置要到下一步结束重测才补上黑框。iframe 里的敏感输入框位置无法换算到窗口、页面在同一文档里重建了已登记的输入框，录屏时都删除视频（`mask_failed`）。step 行 `screenshot` 指向的是用例自己的步骤截图，不经过视频打码。

## 7. 段与多端接入

- 一段（segment）是一条有统一换算关系（同一个 `anchor_wall_ms`）的连续录像。第一期一次运行至多一段 Web 录像：从第一个 Web 用例的窗口摆好后开始，到整次运行结束停止；两个 Web 用例之间（跑 API 等用例时）也在录，这些时段在成片里整帧涂黑（`blackouts[]`，`reason = outside_case`）。
- 以后接入 Android / 桌面 / 远程桌面录制时：新增段，`side` 为该端，`recorder` 为新的录制器标识，`capture` 用新的 `kind` 描述该端的几何，`alignment.method` 可以是新方法；该端事件的 `segment` 指向它的段、`recorded` 按同一规则计算。多段 **MAY** 各自一个文件，也 **MAY** 拼进同一文件（同一文件内各段的 `[start_ms, end_ms]` 不重叠）。这些都不改变任何已有字段的语义，属于同一主版本内的扩展。
- 读方按事件的 `segment` 找到段，再按段的 `file` 打开文件、按 `video_ms` 定位；**MUST NOT** 假设只有一段或文件名总是 `process.mp4`。

## 8. 派生文件

`process.md`、`steps.vtt`、`keyframes/` 都是派生物，**MUST NOT** 作为事实源：自动化测试与程序 **SHOULD** 读 trace 与 manifest；派生物与 trace 有出入时以 trace 为准。

- **`process.md`**：只由 trace 事件与 manifest 渲染，同一输入 **MUST** 渲染出相同字节。固定结构：标题 `# codebaby 运行过程记录`、读法说明、`## 运行信息`、`## 用例与步骤`（每个用例一个 `###` 小节；界面用例一张步骤表，每个 step 恰好一行；未录屏的端标「未录屏」）、`## 遮挡时段`、`## 涂黑时段`（可选节：录屏开启且 `manifest.blackouts` 非空时才出现，列出每个涂黑区间的段、起止 `mm:ss.SSS` 与原因；步骤时间区间与涂黑区间有重叠（两端各放宽一帧）的步骤在「说明」列标注「该步画面已部分或全部涂黑」）、`## 录制缺口`、`## 打码区域与残余风险`、`## 备注`。
- **`steps.vtt`**：`WEBVTT` 头；每个 `recorded: true` 的 step 一条字幕，起点 = `video_ms`，终点 = 起点 + max(`duration_ms`, 500)，文本为 `#<步号> <标题>` 加结果（✔ 通过 / ✘ 失败 / ⏭ 跳过）。
- **`keyframes/`**：两类帧——每个录到的步骤开始、结束各一帧（帧号 = ⌊`video_ms` × `fps` / 1000⌋，同帧去重；落在涂黑区间内的不抽），与画面明显变化的场景帧（用于抓住短暂出现的提示；落在涂黑区间内的丢弃）。总数至多 300，其中场景帧至多 100，先保步骤帧，超出时 `keyframes.truncated` 为 true。场景帧落在某步 `[video_ms, video_ms + duration_ms]` 内的挂到该步 `keyframes`，其余列在 `manifest.keyframes.scene`。被取消的运行、没有成片时不抽帧。帧的长边不超过 `codebaby.json` 的 `video.maxWidth`。读方 **SHOULD** 从 step 行的 `keyframes` 与 `manifest.keyframes.scene` 取路径，从文件名取时间（见下）。

**关键帧文件名（契约）**：`keyframes/` 下每个文件名 **MUST** 匹配

`^([0-9]{8,})-(c([0-9]+)-s([0-9]+)-(start|end)|scene)(-[0-9]+)?\.jpg$`

- 第 1 组是该帧的视频时间（毫秒，十进制，左补零到至少 8 位；超过 8 位时照常变长），读方 **MAY** 按十进制整数解析，得到 `video_ms`。本版本关键帧都抽自 `manifest.video.file`，时间是该文件时间轴上的毫秒。
- **步骤帧**（`c<case>-s<step>-start|end`）：`case` / `step` 同 trace 的同名字段。`start` 帧的时间 = 该步 `video_ms`；`end` 帧的时间 = min(该步 `video_ms` + `duration_ms`, 所在段 `end_ms`)。实际抽出的是帧号 ⌊时间 × `fps` / 1000⌋ 那一帧，画面时刻比文件名时间早不到一帧。几个步骤落在同一帧时只抽一个文件，以第一个引用它的步骤（按 trace 顺序）命名，并列入每个引用它的步骤的 `keyframes`——所以 step 行 `keyframes` 里的文件名，其 `c` / `s` 可能是相邻的另一步。
- **场景帧**（`scene`）：时间 = 该帧的显示时间（毫秒）。落在某步 `[video_ms, video_ms + duration_ms]` 内的挂到其中开始最晚的那一步；`manifest.keyframes.scene[].video_ms` **MUST** 等于其文件名前缀。
- 末尾 `-2`、`-3` … 只在文件名重复时追加，不影响时间。

## 9. 分析说明与分析结果（codebaby.process-analysis/1）

- `ANALYZE.md` 是给外部 AI 的说明。写方 **MUST** 逐字节写入写包的那个 codebaby 版本内置的模板。模板措辞可以在同一主版本内改进，但 **MUST NOT** 改变它要求的输出契约（`codebaby.process-analysis/1`）。它规定：能看视频的模型读 `process.mp4`，只能看图的读 `keyframes/` + `trace.jsonl` / `process.md`；必须输出逐步复核、异常、耗时热点、用例本身的优化四类结论，且每条带视频时间戳。
- 分析结果是一个 JSON 对象，遵循 `docs/schema/process-analysis.schema.json`：
  - `format`：`codebaby.process-analysis/1`
  - `package`：`{run_id, format}`，被分析的包（`run_id` = trace 首行的 `run_id`，`format` = `manifest.format`）
  - `items[]`：每条结论——`category`（`step_check` / `anomaly` / `hotspot` / `case_improvement`）、`severity`（`info` / `low` / `medium` / `high`）、`case`（整数）、`step`（整数或 null；`step_check` 必须是整数）、`segment`（整数或 null，**必填**：`video_ms` 所在的段，取自 trace 对应行或 `manifest.segments`；与 `video_ms` 同为 null 或同为非 null）、`video_ms`（整数或 null，**必填**：证据在视频里的起点；只有结论没有任何画面证据——所涉事件都是 `recorded: false`——时才为 null；视频已被删除（`video.file` 为 null，如 `all_passed` / `mask_failed` / `interrupted`）时，涉及 `recorded: true` 事件的结论仍 **MUST** 照抄 trace 的 `video_ms` / `segment`，并在 `evidence` 里注明「无画面可核」；`step_check` 必须是整数）、`video_end_ms`（整数或 null，可省略：证据是一段时间时的终点，不小于 `video_ms`，`video_ms` 为 null 时它也只能是 null 或省略）、`verdict`（`supported` / `unsupported` / `uncertain`，`step_check` 必填）、`evidence`（必填、非空；视频已被删除时注明「无画面可核」）、`suggestion`（字符串或 null）
  - `summary`：总体结论（非空）
- schema 表达不了的约束由读方校验：`video_end_ms` ≥ `video_ms`；`segment` 指向存在的段；每个 `recorded: true` 的 step 恰好一条 `step_check`（包里有可看的画面时）。
- 分析结论只是建议与证据时间戳，**MUST NOT** 改变 codebaby 的判定；`case` / `step` **MUST** 对应 trace 中真实存在的行。

## 10. 一致性检查清单

自动化测试校验一个过程包时 **SHOULD** 至少检查以下各项；前提是 `manifest.json` 存在（不存在即不完整包，见第 1 节，只检查「没有 `.recording.mp4`」与「没有未打码的视频」）：

1. `manifest.json` 通过 `process-manifest.schema.json`，`trace.jsonl` 每一行通过 `process-trace.schema.json`；`manifest.format` 与 trace 首行 `format` 都是 `codebaby.process/1`。
2. 第 N 行 `seq` = N − 1；只有首行是 `run`；`run_id` 等于 `manifest.run.id`；其余行 `wall_ms` 非递减。
3. 每个 `video_ms` 非 null 的事件：`segment` 非 null 且指向存在的段，`video_ms` = `wall_ms` − 该段 `anchor_wall_ms`，且落在该段 `[start_ms, end_ms]` 内；`video_ms` 为 null 的事件 `segment` 也为 null、`recorded` 为 false。
4. 同一用例内 `video_ms` 非 null 的 step 行，按 `step` 升序排列后 `video_ms` 单调不减。
5. `video.file` 非 null 时文件存在且 `removed_reason` 为 null；为 null 时 `removed_reason` 非 null。`process/` 里没有 `.recording.mp4`。
6. 每个 step 行的 `keyframes` 与 `manifest.keyframes.scene[].file` 指向的文件都存在；`keyframes.count` 等于 `keyframes/` 下的文件数且不超过 `keyframes.limit`；每个文件名都匹配第 8 节的格式；步骤帧前缀等于第 8 节规定的时间；`scene[].video_ms` 等于其文件名前缀；没有关键帧落在 `blackouts[]` 区间（两端各放宽一帧）内。
7. `masks[]` 里每条的 (`case`, `step`) 对应一条 step 行，且该行 `masked` 为 true。
8. 用了 secret 变量的运行：各文本文件里不出现 secret 原文，且出现 `****`（成对检查）。
9. `ANALYZE.md` 与写包的 codebaby 版本内置的模板逐字节相同；同一 trace 与 manifest 重新渲染出的 `process.md` / `steps.vtt` 与包内文件逐字节相同。
