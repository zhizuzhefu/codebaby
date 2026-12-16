# Web 录屏与过程包

> `codebaby guide video` · 过程包的字段与时间语义见 `codebaby guide process`

Web 用例在本机有界面的 Chrome 里跑时，可以用 ffmpeg 把整个过程**真实录屏**（不是截图拼接），运行结束后得到一个**过程包**：视频、统一时间轴、可读日志、字幕、关键帧和清单。
用途：事后复盘一次失败、把现场交给别人看，或交给 AI 逐步复核、找异常和耗时热点。codebaby 本身不调用任何大模型。

- 缺省关闭，关闭时行为与不装本功能完全一致（不检查 ffmpeg、不建 `process/` 目录）
- 第一期只录 Web；API / exec / Android / 桌面 / VNC 用例也会写进时间轴，但标「未录屏」
- 仅本机执行：不支持远程浏览器，也不支持远端 Runner

## 怎么开

`codebaby.json` 的 `video`（三个字段都可省略）：

```json fragment
"video": { "mode": "failed", "fps": 10, "maxWidth": 1280 }
```

| 字段 | 缺省 | 说明 |
|---|---|---|
| `mode` | `off` | `off` 不录；`always` 总是保留视频；`failed` 运行全部通过时删除视频，有失败 / 阻断 / 取消才保留 |
| `fps` | `10` | 帧率，1–60 |
| `maxWidth` | `1280` | 成片最大宽度（像素，320–3840）；页面内容区更宽时等比缩小 |

命令行开关 `--video` 优先于配置，`run`、`workflow <key>`、`verify` 都支持：

```bash
codebaby run --video                  # 等同 --video=always
codebaby run --video=failed           # 只在失败时保留视频
codebaby run --video=off              # 覆盖配置，不录（CI 上常用）
```

带值**必须写等号**（`--video=failed`）：`codebaby run --video collections/a.json` 里的路径不会被当成 `--video` 的值。`send` 单发永不录屏。

## 前置条件

录屏开启（且不是 `--dry-run`）时，**运行开始前**统一检查，任一不满足就退出码 2，stderr 以「无法录屏，运行未开始：」开头并逐条列出全部原因，不执行任何用例、不写历史。

- macOS（第一期只支持 macOS）
- 装了 ffmpeg：`brew install ffmpeg`；也可以用环境变量 `CODEBABY_FFMPEG` 指定路径。ffmpeg 要能列出可录制的屏幕，并带有 `h264_videotoolbox` 或 `libx264` 编码器
- 屏幕录制权限：系统设置 → 隐私与安全性 → 屏幕录制，给运行 codebaby 的程序（终端 / codebaby.app）打开，然后重启该程序
- 有界面的 Chrome：不能配 `web.endpoint` / `CODEBABY_BROWSER_URL`（远程浏览器），`web.headed` 不能为 `false`
- 在项目内运行（找得到 `codebaby.json`），`video.fps` / `video.maxWidth` 在范围内

远端执行（`--remote`，或 `codebaby.json` 的 `remote` 生效）与录屏互斥：客户端在连接远端之前报错，加 `--local` 在本机跑，或加 `--video=off`。

`codebaby doctor` 在 `video.mode` 不是 `off` 时会逐条检查以上条件：问题各一条错误项，全部满足时给一条「录屏就绪」。想先排查环境再跑，先 `codebaby doctor`。

## 运行时的注意事项

- 录屏会话里 Chrome **强制有头**，窗口固定在屏幕左上角、尺寸取项目级视口（`web.viewport`，缺省 1280×800）；录屏期间**不模拟视口与设备像素比**，页面按窗口的实际内容区和屏幕的像素比渲染（模拟时截图瞬间会闪出一帧缩小的画面，输入框会跑出打码框）。用例自己的视口与项目级不同时，录屏时按录制窗口的尺寸渲染，布局可能与不录屏时不同，清单 `notes` 里会记一条；步骤截图按屏幕像素比保存（Retina 上更清晰，最长边仍不超过 1600）
- **录像只含页面内容区（视口），不含标签栏和地址栏**：URL 里的 token、GET 提交带进地址栏的表单值不会进视频；Chrome 自己弹出的气泡、信息栏若盖到内容区上，仍会被录到
- **录制期间不要遮挡、移动或最小化 Chrome 窗口**，也不要切到别的应用：视频录的是屏幕上看到的内容。codebaby 每个 Web 用例开始时会把窗口带到前台，并持续记录被其他应用遮挡、Chrome 不在最前、找不到窗口的时段（`manifest.occlusions`，只记应用名，不记窗口标题），与之重叠的步骤标 `occluded`。注意：运行 codebaby 的终端在输出刷新时**可能把自己抢回前台**、盖住 Chrome（取决于终端程序），被抢的时段会记为遮挡；需要干净的录像时，把输出重定向到文件（`codebaby run --video … > run.log 2>&1`）或让终端窗口不与 Chrome 窗口重叠
- 整次运行是**一段连续视频**：Web 用例之间（例如跑 API 用例时）也在录，但成片里只保留被测页面的画面——第一个 Web 用例开始前、用例之间、最后一个用例结束后整帧涂黑；被其他应用遮挡、找不到 Chrome 窗口的时段同样整帧涂黑（Chrome 只是不在前台、仍在最上层时不涂）。涂黑时段登记在 `manifest.blackouts`，视频时长与时间轴不变，关键帧不取自涂黑时段
- 没有 Web 用例时不启动 ffmpeg，但其余文件照写
- ffmpeg 中途意外退出不会改变用例结论：之后不再录，缺口记入 `manifest.gaps`，运行结束提示里会有一条说明
- Ctrl-C 会先收尾再退出（退出码 128 + 信号号），不会残留 ffmpeg 进程。成片总要经过打码与涂黑这一遍后处理（开头总在 Web 用例之外），只有在中断宽限内处理完才保留视频，来不及就删除（`removed_reason = interrupted`；连包也没来得及写时 `process/` 下没有 `manifest.json`，是不完整包），不留未经处理的视频。收尾期间再按一次会立即退出，同时通知 ffmpeg 停止录制、删掉还没处理的原始录像
- 桌面端运行中退出应用（⌘Q 或关闭窗口）同样先停止录制再退出，不会残留 ffmpeg 进程，并删除来不及打码、涂黑的原始录像；运行被打断，来不及写包（`process/` 下没有 `manifest.json`，是不完整包）
- 录屏时 codebaby 会在被测页面里给 secret 输入框设一条内联样式 `-webkit-text-security: disc`（只在该元素自身上，不加属性、不插样式表），所以步骤截图里它也显示为圆点；读取该元素 `style` 属性、或监听样式变化的用例，录屏与不录屏时结果可能不同

## 产物

位置：本次运行证据目录下的 `process/`，写历史的运行为 `.codebaby/runs/<运行ID>/process/`，`--no-history` 时为 `.codebaby/scratch/<运行ID>/process/`。运行结束时终端会提示过程包路径。

| 文件 | 一句话 |
|---|---|
| `process.mp4` | 真实屏幕录像，裁剪到 Chrome 的页面内容区（视口），secret 区域已打码，Web 用例之外与被遮挡的时段整帧涂黑 |
| `trace.jsonl` | 统一时间轴，机器可读，是**唯一事实源**，每一步带墙钟时间与视频时间 |
| `process.md` | 由 trace 渲染的详细操作日志，人和 AI 先读它 |
| `steps.vtt` | WebVTT 字幕，每个录到的步骤一条（标题 + 结果），播放器里与视频对齐 |
| `keyframes/` | 从打码、涂黑后的成片抽取的关键帧（不取自涂黑时段）：每步开始 / 结束各一帧，加画面明显变化的场景帧（抓短暂出现的提示）；文件名带视频时间 |
| `manifest.json` | 格式版本、运行信息、录制参数、对齐误差、缺口、遮挡、打码区域、涂黑时段 |
| `ANALYZE.md` | 给外部 AI 的分析说明与输出格式要求 |

格式是有版本的契约（`codebaby.process/1`）。字段、时间换算与版本演进规则见 [process-package](process-package.md)（`codebaby guide process`），这里不重复。

## 交给 AI 分析

codebaby 不做分析，只产出包。把包交给能读文件的 AI CLI，指令写在包里的 `ANALYZE.md`：

```bash
builder clink --tier pro "按 <过程包目录>/ANALYZE.md 分析这次运行，读 <过程包目录>/process.md 与 <过程包目录>/process.mp4"
```

- 能看视频的模型：读 `process.md` 了解全貌，再按其中的视频时间定位 `process.mp4`
- 只能看图的模型：读 `process.md` + `trace.jsonl`，按步骤引用 `keyframes/` 里的帧
- 要求模型输出的结论分四类：逐步复核、异常、耗时热点、用例本身的优化，每条带视频时间戳

## 隐私：打码规则与残余风险

- **文本**：trace、`process.md`、`steps.vtt`、`manifest.json` 与运行结束提示里，secret 变量的值和 Authorization、Cookie 等凭据一律是 `****`
- **视频**：Web 的 `fill` / `select` 步骤，目标是密码框，或填入 / 选择的值含 secret 变量值时：
  - `fill`：录屏时先让该输入框的文字按圆点显示，再填写（明文不上屏）；codebaby 会读回确认圆点已生效，没生效就删除视频
  - `fill` 与 `select`：该元素区域从这一步开始到用例结束被黑块遮住（打码在成片后处理）；之后每一步结束重测它的位置，移动后的新位置也补上黑块；Chrome 窗口被平移时按位移补上黑块
  - 位置无法确定（重测失败、找不到已登记的元素、窗口尺寸变了）时删除视频（`removed_reason = mask_failed`）
  - 页面在同一文档里移除或重建了已登记的输入框（例如框架重新渲染，新节点不按圆点显示）时同样删除视频；页面跳转到另一个文档或标签页被关闭后，旧输入框不再显示，不受影响
  - 关键帧抽自打码后的成片
- **只保留被测页面**：不在任何 Web 用例进行中的时段（开头、用例之间、结尾尾帧），以及被其他应用遮挡、找不到 Chrome 窗口的时段，成片里整帧涂黑（`manifest.blackouts`），你自己的屏幕内容不会留在视频或关键帧里
- 打码 / 涂黑失败，或运行被中断来不及处理时，**不留视频**（宁可没有视频也不留明文）
- **残余风险**（清单 `notes` 里会写明）：
  - 页面在别处回显了该值，视频里仍可能看到
  - `select` 的选中项含 secret 时只有黑块遮挡与位置跟踪，没有圆点保护
  - iframe 里的敏感输入框位置无法换算到窗口：录屏时一律删除视频（`mask_failed`）；按屏幕文字（`ocr`）定位的输入框没有页面节点，同样删除视频
  - Chrome 自己的信息栏、下载栏、查找栏让页面内容区下移而窗口外框不变时，要到下一步结束重测才补上新位置的黑块
  - 其他应用遮挡窗口的时段按约每 250 ms 一次的采样判定后整帧涂黑，两端各外扩一帧 + 对齐误差，再各外扩一个采样周期（采样记下的起止比遮挡者实际出现 / 离开最多晚一个周期）；遮挡若短于一次采样间隔、恰好落在两次采样之间没被采到，那一瞬间仍可能录到遮挡者
  - Chrome 窗口在录制期间被移开、只和录制区域部分相交时，不算遮挡、不涂黑：录制区域里露出的其他应用画面（桌面或别的窗口）会留在视频里
- 视频与关键帧是**敏感产物**：可能含有页面上的业务数据，不要提交进仓库、不要发到公开渠道；交给外部 AI 前先确认能接受它被看到

## 排障

打码位置不对、或视频因 `mask_failed` 被删而想知道原因时，设环境变量 `CODEBABY_VIDEO_GEOMETRY_LOG` 为一个文件路径再跑：

```bash
CODEBABY_VIDEO_GEOMETRY_LOG=geometry.jsonl codebaby run --video …
```

- 每行一个 JSON 对象，`event` 为：`window_ready`（窗口外框与内容区原点）、`secret`（登记的输入框矩形与换算后的打码矩形）、`track`（每步结束重测到的位置，已离开页面记 `gone`）、`track_failed`（保护没生效或重测失败的原因）、`step`（每步结束时的页面滚动位置与窗口尺寸）、`segment`（视频零点与时长）、`window_move`（Chrome 窗口外框偏离录制区域的时段）
- 只有几何数字、时间戳和用例显示名，**不含画面，也不含 secret 的值**
- 开启后每一步多一次页面求值；内容追加写入，用完删掉该文件。不设这个变量时什么都不写

## 保留与清理

- `mode=failed`：运行通过时视频与关键帧被删除（`manifest.video.removed_reason` 为 `all_passed`），其余文件保留；有失败、阻断或被取消时视频保留
- 过程包在证据目录里，随运行历史的清理（自动淘汰旧记录，或 `codebaby history rm` / `history clear`）整目录删除
