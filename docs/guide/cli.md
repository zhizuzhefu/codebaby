# 命令与调度协议

> `codebaby guide cli` · 给 AI / CI 调度 codebaby 用：闭环、退出码、报告字段

被测服务由调度方自己启动；codebaby 只发请求、断言、给结论。

## 闭环

```text
写 / 改用例 → validate（exit 2 → 读 issues 修配置）→ run --dry-run（审阅 curl）
→ run --report json（exit 1 → 读 tests[].detail 修用例或被测代码）→ run --failed → … → verify（exit 0 才算完成）
```

## 退出码

| exit | 含义 | 应对 |
|------|------|------|
| 0 | 全部通过 | 完成 |
| 1 | 用例失败（断言不成立 / 传输错误 / 脚本运行错误） | 读 `--report json` 的 `results[].tests[].detail` 与 `response` 快照 |
| 2 | 无法完成验证（配置或计划错误、必验用例未跑或没执行断言） | 读 `verify --report json` 的 `blocked`、`coverage.unverified[]` 和 `issues[]` |

2 也是「用法或路径错误」（路径不存在、参数不对、配置文件读不了）的退出码：没有开始验证，所以不是 1。CI 里 1 = 被测系统有问题，2 = 先修配置 / 命令再来。

## 报告格式

`--report term`（缺省，给人看）/ `json`（给 AI 和脚本）/ `html`（带截图的单文件）/ `junit`（JUnit XML 到标准输出，给 CI 的测试面板）。`run`、`workflow` 支持全部四种，`verify` 支持 term / json / junit。

```bash
codebaby verify --workflow smoke -e ci --report junit > junit.xml
```

junit 里：断言不成立 = `failure`，请求没发出去 / 界面步骤出错 = `error`，跳过 = `skipped`；一个目录一个 `testsuite`，用例名是 `testcase` 的 `name`，文件路径在 `file`。

## 校验

```bash
codebaby validate -e dev --report json
```

```json fragment
"ok": false, "errors": 1, "warnings": 2,
"issues": [
  { "file": "collections/a.json", "level": "error", "rule": "expect-matcher", "message": "expect.body.code：运算符对象里有未知运算符 lenn（…）" },
  { "file": "collections/b.json", "level": "warn", "rule": "prefer-expect", "message": "JS 断言可以写成声明式 expect：…（codebaby fmt --fix · guide expect）", "fixable": true },
  { "file": "collections/c.json", "level": "warn", "rule": "undefined-var", "message": "变量 {{token}} 无定义来源" }
]
```

- error 规则：`schema` `json-parse` `serde-parse` `script-syntax` `expect-path` `expect-matcher` `expect-status-dup` `expect-stream` `request-stream` `capture-source` `cases-file` `multipart-file` `workflow-path` `workflow-env` `workflow-needs` `env-missing`
- warn 规则（写法建议，消息里带 `guide <主题>`）：`prefer-expect` `prefer-capture` `legacy-expect-status` `long-js-test` `hardcoded-base-url` `redundant-number` `env-guard-script` `undefined-var` `workflow-empty` `workflow-needs`（依赖的流程固定了别的环境）
- `"fixable": true` 的由 `codebaby fmt --fix` 自动改写（语义不变）；`codebaby fmt --fix --check` 只列出不改

## 运行与报告

```bash
codebaby run --dry-run                 # 每个用例编译出的 curl（可直接粘贴执行），不发请求
codebaby run -e dev --report json -o out/
codebaby run --failed                  # 只重跑最近失败的，自动带上捕获变量的前置用例
codebaby run --video                   # Web 用例真实录屏并产出过程包（同 --video=always；带值须写等号：--video=failed / --video=off），见 `codebaby guide video`
codebaby run --tag smoke --name 登录   # 过滤
codebaby send collections/orders/01-创建订单.json --suggest   # 单发：完整响应 + 建议的 expect / capture
codebaby send collections/chat/01-流式对话.json --stream-view concat --suggest   # 流式实时输出（events / concat / raw，--raw 等价 --stream-view raw，与 --stream-view 互斥）
```

- `send` 用到前面用例捕获的变量（如 `token`）时，自动先运行捕获它的用例
- `send` 调试 HTTP 流式响应时，响应头到达即打印状态、TTFB 与响应头，并边收边实时打印每帧（未传 `--raw` / `--stream-view` 时，配置了 `request.stream.concat` 默认 `concat`，否则 `events`）；流结束输出统计尾行与 `--suggest`（含 `expect.stream` 与 `capture: stream:*` 建议）。Unix 上按第 1 次 Ctrl-C（`SIGINT`）优雅中止流、保留已收帧并继续输出尾行 / `--save-body` / `--suggest`，以退出码 `130` 退出；第 2 次 Ctrl-C 立即强制退出

- `--video` / `--video=always|failed|off`：`run`、`workflow <key>`、`verify` 共有，覆盖 `codebaby.json` 的 `video.mode`；只支持本机执行（远端 Runner 会拒绝，须加 `--local` 或 `--video=off`），`send` 不录屏。前置条件、产物与隐私提示见 `codebaby guide video`，格式规范见 `codebaby guide process`
- `results[].tests[]`：`{expr, pass, detail}`，如 `{"expr": "body.code = 0", "pass": false, "detail": "期望 0，实际 4030001"}`
- `results[].description`：用例的场景描述（用例里写了 `description` 才有）
- `results[].request`：实际发出的请求 `{method, url, headers, body}`（变量已替换、pre 脚本和自动 Cookie 已生效）
- `results[].tests[].actual`：声明式断言实际取到的值（通过的也有）
- `results[].response`：响应快照（失败 ≤16000 字符、通过 ≤8000 字符；WebSocket / gRPC 带 `frames` 消息时间线）
- 打码：Authorization / Cookie 等凭据（名字含 token、secret、password 等的请求头和 URL 参数也算）、secret 变量的值都打码成 `****`，8 个字符以上的凭据出现在报告别处（如登录响应体）也一并替换。范围：所有报告、运行历史（`history --json` 读出的旧记录也打码）、`--json-stream` 事件、`-o` 落盘的响应头、终端输出（结果表、`-v` 的 curl / 预览 / 日志）。导出（`export` 的 html / json / text、`--report html`）和 `run --json-stream` 事件流还会按字段名（password、token 等）给请求体、响应体和脚本日志打码，`--report json` 标准输出、运行历史和终端不按字段名打码。`codebaby send` 的单发结果不打码。需要保留原始值的凭据，放进 secret 变量或环境变量里
- `compare`：与上次同环境运行对比 `{newFailures, fixed, stillFailing}`，先处理 `newFailures`
- `-o out/`：每个用例的完整响应落盘 `out/**.resp.json`（响应头按名字打码，响应体里出现的本用例请求凭据换成 `****`）

## 完整验证（交付结论）

```bash
codebaby verify --workflow smoke -e test --plan --report json
codebaby verify --workflow smoke -e test --report json \
  --require-case 'collections/report/01-list.json' \
  --require-case 'collections/report/02-image.json'
```

- `--plan` 只读配置。每个条目指一个用例实例（数据驱动按行展开），列出文件、方法/协议、用户、是否必验、是否跳过及可能的副作用。会展示配置的 HTTP 重试次数。脚本、界面循环和网络重试的实际操作次数由运行决定。预览退出 `0` 表示计划可用，验收结果要运行后才有。
- `--workflow` 只运行选中的流程及其依赖。省略时仍计划执行 `collections/` 和当前环境的流程；同一个可能有副作用的用例同时被独立集合和流程选中时，执行前报错。显式写入流程的重复步骤会按计划执行。
- `--require-case` 可重复，按项目相对 JSON 路径固定约定的必验场景。同一文件的全部计划实例都要核对。必验文件缺失、被过滤或不属于所选流程时，执行前列出来。未指定时，计划中的全部用例实例均为必验。指定后，计划中的其余用例仍执行，失败仍计入结论，可用来登录、准备或清理数据。
- 必验用例实际执行了 `expect`、`tests`，或满足了界面 `expect` / `waitFor` 条件，才有验收证据。图像入口可以用上一步捕获地址，断言下载返回成功及预期的图像内容类型。截图数量用业务约定的期望值检查，响应快照用于取证。
- `coverage.required` / `coverage.checked` 是必验与已检查数量，`coverage.unverified[]` 给出文件、阶段、用户和原因。已执行但失败的断言也计入 `checked`，其失败记录在 `results[].tests[]`。通常 `0` 为通过、`1` 为用例失败、`2` 为验收不完整。`steps[]` 为各阶段，`blocked` 为阻断原因。原始执行计数仍在 `total`、`passed`、`failed`、`skipped`。
- 全量验证时，固定了其他环境的流程显示为 `notRun`。如果这个环境没有可验收的用例，结论为验收不完整。

## 远端执行（Runner）

```bash
# 远端主机启动服务（默认 127.0.0.1:17420；必须设 Token，除非显式传 --no-auth）
CODEBABY_TOKEN=... codebaby serve --listen 127.0.0.1:17420
codebaby doctor --remote runner.example:17420 --json   # 探测远端健康、平台与协议能力

# 本机触发远端执行（默认端口 17420；Token 读 --remote-token-env / codebaby.json remote.tokenEnv / CODEBABY_TOKEN）
codebaby run --remote runner.example:17420 -e test --report html -o out/
codebaby workflow smoke --remote test-host -e test
codebaby verify --workflow smoke -e test --remote runner.example:17420
codebaby run --local                                   # 忽略 codebaby.json 的默认 remote 配置，强制本机执行
```

- 优先级：`--local` > `--remote <ADDR>` > `codebaby.json` 的 `remote.address`（`{"remote": {"address": "runner.example:17420", "tokenEnv": "CODEBABY_TOKEN", "timeoutMs": 30000}}`）> 本机执行。`verify --plan` 仅在显式传 `--remote` 时走远端。
- 控制通道直连远端节点，不走业务 `--proxy`；`--proxy` / `--no-proxy` 会转发给远端 worker。产物（`.codebaby/runs/` 含截图、`report.html`、`-o` 响应文件）执行后自动拉回本机并清理远端隔离工作区。

## 其他

`CODEBABY_HOME` 指定用户级根目录，项目建在 `<根>/projects/<名字>`；没设置时用 `~/.codebaby`。

```bash
codebaby init --name myapi             # 项目建到 ~/.codebaby/projects/myapi（骨架 + 独立仓 AGENTS.md/CLAUDE.md），当前目录不动
codebaby init                          # 缺省建在当前目录；在 Git 仓库里且当前目录不是项目时，改建到 ~/.codebaby/projects/<仓库名>，仓库里不写任何文件
codebaby init e2e                      # 写了路径就建在该路径，包括 Git 仓库内（业务 Git 仓自动写 .claude/rules/codebaby.md）
codebaby guide --init                  # 已有项目补 AI 入口（加 --claude-rules 强制写 .claude/rules/codebaby.md；--update 更新旧版）
codebaby schema --all                  # 四类配置文件的 JSON Schema
codebaby about                         # 版本、官网、源码、文档与反馈地址
codebaby upgrade                       # 升级到最新版本（--check 只检查，有新版本时 exit 1；在 App 里的命令行随 App 自动更新）
codebaby doctor                        # 环境自检：引擎 / 配置 / 环境文件 / baseUrl 可达 / 浏览器 / adb / agent-desktop 与权限（--remote 探测远端 Runner）
codebaby serve                         # 启动远端 Runner HTTP/1.1 服务（--listen / --token / --token-env / --no-auth / --max-jobs / --json）
codebaby import openapi.json -o api/   # OpenAPI 3 / Swagger 2 / Postman v2.1 → 用例
codebaby grpc list                     # gRPC 服务的全部方法；grpc describe <方法> 看请求消息骨架
codebaby new case collections/chat 连接 --ws "{{wsBase}}/chat"   # 也有 --grpc <方法> / --web <地址> / --android <包名> / --desktop <应用> / --vnc <主机> / --exec <命令>
codebaby case new collections/cache 查缓存 --exec "redis-cli GET k"   # 新建本机命令用例（会真实执行命令，见 `codebaby guide exec`）
codebaby web snapshot "{{webBase}}/login"   # 页面上的按钮 / 输入框与可直接粘贴的定位（android snapshot 读设备当前界面）
codebaby android devices               # 已连接的 Android 设备（ANDROID_SERIAL=主机:端口 先自动连接远程设备）
codebaby desktop apps                  # 正在运行的 Mac 应用；desktop snapshot <应用> 读窗口里的元素与推荐定位（需要 agent-desktop）
codebaby vnc snapshot mini --json --no-ocr --timeout 15s   # VNC 单步控制（probe / snapshot / click / move / type / press / scroll / clipboard / drag）：--json 结构化输出（操作类默认动作后 OCR，--no-ocr 跳过）、--timeout、--no-session 直连
codebaby vnc session start mini --idle 10m --json          # VNC 会话模式（macOS / Linux）：start / stop [--all] / status，常驻连接供后续命令复用（见 `codebaby guide vnc`）
codebaby proxy                         # 代理：查看并检查；proxy set <地址> / on / off / unset；任意命令加 --proxy <地址> / --no-proxy 只影响这一次
codebaby case cp collections/orders/02-创建.json 05-创建-vip    # 用例 / 集合：new / rename / cp / rm
codebaby collection rename collections/orders 订单
codebaby history                       # 运行历史；history rm / clear 清理
codebaby export                        # 导出结果交给别人：全部用例的最新结果 → 验收报告-<项目>-<环境>.html，含每个用例的描述、请求、响应、全部检查项（含实际值）；export <运行ID> 导出某一次；-f json / text（text = 结论 + 多端时间线 + 用例明细 + 失败详情的纯文本）、-o 文件或目录、-e 环境
codebaby fmt                           # 字段排序、清理空字段、公共请求头上提 collection.json
codebaby open                          # 在桌面端打开当前项目
```

CI 可先启动被测服务，再运行 `codebaby verify --workflow smoke -e ci --report json > verify.json`。把项目约定的必验文件固定在 CI 命令的 `--require-case` 参数里。
