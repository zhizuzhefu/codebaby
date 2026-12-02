# codebaby 架构设计

> AI 交付的独立验收层，辅助人对 AI 交付的成果验收：用例与实现分离，在接口边界（HTTP / gRPC / WebSocket）与真实界面（Web / Android / Mac 桌面）核对行为；文件目录为集合、JSON 配置 AI 可生成可校验，CLI 与桌面端共用同一核心与运行历史。

## 1. 设计原则

1. **三层分工**：配置层（JSON + Schema，AI 生成/程序校验）、能力层（变量 + 脚本）、引擎层（curl 执行，不造 HTTP 轮子）
2. **AI 原生**：配置有 JSON Schema 约束 → `validate` 程序化校验 → `--dry-run` 编译出 curl 不执行，构成「AI 生成 → 校验 → 自修复」闭环
3. **一切皆文件**：目录树即集合层级，文件名序即执行序，Git 即协作
4. **可替换内核**：Transport / ScriptHost / Reporter 均为 trait，curl 引擎与 QuickJS 沙箱只是当前实现

## 2. 分层架构

```
┌───────────────────────────────────────────────────────────┐
│ CLI 层  clap: init / schema / validate / list / run       │
├───────────────────────────────────────────────────────────┤
│ 编排层  Runner                                            │
│   discover(路径) → plan(过滤) → execute(顺序) → report    │
├──────────────┬────────────────────────┬───────────────────┤
│ 配置层 config │ 能力层                  │ 引擎层 engine     │
│  Project     │  vars: 四层作用域替换   │  Transport(trait) │
│  Env         │  script: ScriptHost     │   └ CurlTransport │
│  Collection  │   (trait)               │    (spawn curl)   │
│  TestCase    │   └ QuickJsHost         │  Response 解析    │
│  + JSON      │   pre/post/tests        │                  │
│    Schema    │   + crypto 函数         │                  │
├──────────────┴────────────────────────┴───────────────────┤
│ 报告层 report: TerminalReporter / JsonReporter            │
└───────────────────────────────────────────────────────────┘
```

## 3. 目录规范（项目布局）

```
myapi/
├── codebaby.json              # 项目配置：全局变量、默认环境、默认超时
├── envs/
│   ├── dev.json              # { "vars": {...} }
│   └── prod.json
└── collections/
    └── orders/               # 一级集合（目录即集合）
        ├── collection.json   # { "name", "vars", "tags" } 集合级配置
        ├── 01-login.json     # 用例（文件名序 = 执行序）
        ├── 02-create.json
        └── 90-refund/        # 二级集合（无限嵌套，collection.json 逐级继承）
```

变量作用域（低 → 高，高层覆盖低层）：

```
codebaby.json vars  <  envs/<env>.json vars  <  各级 collection.json vars  <  运行时 vars（脚本写入）
```

## 4. 用例配置模型（docs/schema/case.schema.json 为准）

```json
{
  "name": "create-order",
  "tags": ["smoke", "order"],
  "skip": false,
  "request": {
    "method": "POST",
    "url": "{{baseUrl}}/orders",
    "headers": { "Authorization": "Bearer {{token}}" },
    "body": { "json": { "sku": "{{sku}}" } },
    "timeoutMs": 5000,
    "retry": 0,
    "insecure": false,
    "followRedirects": false
  },
  "pre":  "req.headers['X-Ts'] = String(Math.floor(Date.now()/1000))",
  "expect": {
    "status": 201,
    "body": { "data.sku": "{{sku}}", "data.items[*].qty": { "gt": 0 } }
  },
  "capture": { "orderId": "data.id" },
  "tests": ["res.timeMs < 1000"]
}
```

- `body` 形态：`{"json": <obj>}`（序列化 + 自动 Content-Type）/ `{"text": "<str>"}`
- JSON body 中 `{{x}}` 写在引号内 → 字符串替换；要求数值写在引号外：`{"qty": {{qty}}}`
- `pre`：请求前，可改写 `req.method/url/headers/body`，辅助 `req.setJson(obj)`
- `expect`：声明式断言（core/expect.rs）：状态码 / 响应头 / 响应体路径 → 期望值或运算符；失败写明「字段 · 期望 · 实际」
- `capture`：声明式捕获：变量名 → 响应体路径或 `header:名称`；取不到值即失败
- `post`（进阶）：响应后、capture 之后执行，写 `vars.*`
- `tests`（进阶）：JS 表达式数组，expect 之后逐条求值
- 写法建议（core/teach.rs）：validate 的 warn 与 `fmt --fix` 的自动改写共用一套规则（JS 断言 → expect、post 取值 → capture …）

脚本沙箱注入：`req`（pre）/ `res`（post、tests）/ `vars`（读写）/ `env`（只读）/ `log()` / `crypto.{md5,sha256,hmacSha256,base64Encode,base64Decode}`

## 5. 核心数据流

```
TestCase ──load──► 合并变量作用域 ──pre 脚本──► ResolvedRequest
        ──编译──► curl argv + body 临时文件
        ──spawn curl──► stdout: %{json} 元数据 / -D: 响应头 / -o: 响应体
        ──解析──► Response ──capture──► vars 回写 ──post 脚本──► vars 回写
        ──expect 逐条求值 ──tests 逐条求值──► CaseResult ──聚合──► Report
```

关键点：
- curl 参数数组经 `std::process::Command` 直接传递，**不经 shell**，天然免疫注入
- 响应元数据来自 `-w '%{json}'`（curl ≥ 7.75），避免混合输出解析
- curl 退出码非 0（连接拒绝/超时/DNS）作为传输错误报告，不进入断言阶段

## 6. 模块与扩展点

| 模块 | 职责 | 扩展点 |
|------|------|--------|
| `config` | Project/Env/Collection/TestCase 模型与加载（serde 严格模式，未知字段报错） | 新配置字段由 Schema 同步约束 |
| `vars` | 四层作用域栈、`{{}}` 替换 | 新变量来源（如 keychain） |
| `engine::Transport` | `execute(ResolvedRequest) -> Response` | 替换为 libcurl FFI / 内置 HTTP（二期协议扩展） |
| `engine::ui::UiDriver` | 界面驱动：find / actionable / click / fill / … / screenshot / failure_scene | Web = `engine::web`（CDP，`engine::cdp` 同步客户端 + 浏览器进程）；Android = `engine::android`（adb + uiautomator）；Mac 桌面 = `engine::desktop`（agent-desktop 无障碍树）；远程桌面 = `engine::rkvm`（VNC / RFB，协议客户端是独立 crate `rkvm`：只有屏幕和键鼠，按 OCR 定位，ZRLE / zlib 无损压缩，经项目代理规则连接，不调用外部程序；macOS 屏幕共享走苹果 3.889 扩展：剪贴板读写、输入法通知与自动切换、按距离滚动，见 `rkvm::apple`）；新平台实现同一 trait，并在 `UiKind` 加一项 |
| `engine::ocr` / `ocr_match` | 屏幕文字识别：`Engine` trait（macOS = Vision，进程内调用）+ 按画面哈希的识别缓存；匹配（归一化 / 容错 / 区域 / 同一横排）与换算成通用 `Element`（`visual`）。驱动无关，作用在 `UiDriver::screenshot` 上，三端共用 | 新平台实现 `Engine` |
| `runner::ui` | 界面步骤循环（自动等待、断言、捕获、截图标注、失败现场），各驱动共用；`ocr` 定位在这里分流到 `ocr_match::find` | 新动作 / 新定位 |
| `script::ScriptHost` | `run_pre / run_post / eval_tests / compile_check` | 替换 JS 引擎；表达式方言 |
| `runner` | 目录发现、排序、过滤、fail-fast、顺序执行、并发（二期） | 调度策略 |
| `report::Reporter` | 终端美化 / JSON /（二期 junit、html） | 新报告格式 |
| `validate` | Schema 校验 + serde 严格解析 + lint（未定义变量、脚本预编译） | 新 lint 规则 |

## 7. 校验闭环（AI 原生机制）

```
AI 拿 docs/schema/case.schema.json 约束生成配置
        │
        ▼
codebaby validate collections/     # 结构 + lint + 脚本语法
        │ 报错：文件/路径/规则，结构化输出
        ▼
codebaby run collections/ --dry-run # 编译出 curl 命令打印，不执行
        │
        ▼
AI 依据报错自修复 → 循环直到通过
```

## 8. 技术选型

| 组件 | 选型 | 理由 |
|------|------|------|
| CLI | clap v4 derive | 子命令 + 补全 |
| 配置 | serde + serde_json（deny_unknown_fields） | 严格解析即第一层校验 |
| 脚本 | rquickjs（QuickJS） | 100% ES2020、静态链接、测试同学零学习成本 |
| 引擎 | `curl` crate（libcurl 官方 binding，static-curl 静态链接） | 单二进制内嵌 libcurl：零外部进程/动态库依赖，行为与系统 curl 一致（TLS/代理环境变量/HTTP2），dry-run 仍展示可复现 curl 命令 |
| 加密 | md-5 / sha2 / hmac / base64 | 脚本 crypto 函数的 Rust 后端 |

## 9. 演进记录（v0.2 架构）

- **执行模型**：串行（目录序+setup/teardown）→ 两阶段并行（`--parallel`，依赖用例自动串行前置）；副作用与 tag 过滤严格隔离
- **传输层**：`Transport` trait 收敛为 `execute(&ResolvedRequest) -> Response`；实现为 libcurl binding（static-curl，全内存执行无临时文件），hyper 实验引擎已移除
- **脚本层**：QuickJS Runtime 线程池化 + Context 每执行新建（隔离等价、开销降 90%）；`http.*` 受控同步请求；异常全透传（name/message/stack 行号修正）
- **变量层**：四层作用域 + `VarVal` 原生类型域（捕获的 number/bool 注入还原）；`{{var:number/bool}}` 类型标注、`{{%ENV}}` 进程环境、`{value,secret}`/`{from:env}` 对象形态（全输出层脱敏）
- **编排层**：`workflows`（codebaby.json）多阶段编排，runtime vars 跨步骤传递；取代外部 shell 脚本
- **校验闭环（AI 原生）**：四类 JSON Schema 内置（validate 程序化校验防漂移）；退出码 0/1/2 语义；`validate --json` 结构化 issue（file/level/rule/message）；失败响应快照 + `-o` 响应落盘供 LLM 分析；`doctor` 环境预检——协议见 docs/guide/cli.md（`codebaby guide cli`）
- **导入生态**：OpenAPI 3 / Swagger 2 / Postman v2.1 / curl 命令
- **界面验收（Web / Android / Mac 桌面）**：第 4、5、6 种「协议」，与接口用例共用断言 / 捕获 / 变量 / 集合 / 流程 / 历史。
  Web 自写最小 CDP 客户端驱动本机 Chrome / Edge（不依赖 Playwright / Node），每个用例一个独立浏览器上下文，
  角色 + 名称 / 表单标签走浏览器无障碍树；Android 走 adb + uiautomator；Mac 桌面调用 agent-desktop 命令行读取 macOS 无障碍树（整棵树在本地匹配定位，操作走语义调用，不动鼠标，截图按不透明范围裁掉窗口阴影）。步骤循环只写一遍（`runner::ui`），
  每一步截图并标注（`engine::ui::annotate`，image crate），证据进 `.codebaby/runs/<运行 ID>/<用例>/`，
  运行记录绑定 git 提交（`RunMeta.git`），同一提交上时过时不过的用例标为不稳定；最近 30 次的证据全保留、更早的只留失败的。
  界面用例强制串行；运行与判定全程确定性，不调用大模型。
  远程执行：Web 可连远程浏览器（`web.endpoint`：http 调试端口经 /json/version 解析并改写主机，或直接 ws/wss，
  wss 复用 rustls + 平台证书校验；远程浏览器只断开不关闭），Android 网络序列号自动 `adb connect`、`android.server` 连远程 adb server。
- **发布与更新**（`update`）：GitHub Release 是唯一渠道；检查 / 下载 / SHA256 校验 / 替换自身只在 core 实现一遍，
  `codebaby upgrade` 与桌面端自动更新共用，走统一代理规则。桌面端自动更新（`update_app`）：后台下载 DMG → 挂载拷出 .app 到被替换 App 旁边的暂存位置（同卷）→ 在暂存副本上校验（版本、bundle ID、`codesign --verify --deep --strict`、与当前 App 同一 Team ID、`spctl` 公证评估、自带命令行能运行）→ 退出时把替换交给拷到 .app 之外的更新程序（`codebaby __apply-update`）：等所有 codebaby 进程退出、替换前再校验、`renamex_np(RENAME_SWAP)` 原子交换、交换后复检（不对就换回）、写日志与结果文件；动手前发现没有写权限 / 被系统隔离运行 / 开发构建就退回手动下载 DMG。DMG 与命令行包都在本机构建，DMG 签名公证后上传，不使用 CI（见 docs/RELEASING.md）
- **代理**（`engine::proxy`）：一条规则（跟随系统 = 环境变量 → macOS 系统代理设置 / 使用代理 / 直连，本机地址始终直连）覆盖全部对外连接。
  libcurl 原生代理；gRPC / WebSocket / CDP 用自带的 SOCKS5 / HTTP CONNECT 拨号器；本机浏览器经进程内 SOCKS5 中转（浏览器不支持带认证的 SOCKS5）；
  adb 经本地转发端口。设置读写在 `proxy_setting`（CLI `codebaby proxy` 与桌面端项目设置共用）

## 10. 支持矩阵

- 协议：http/https、gRPC、WebSocket；界面：Web（Chrome / Edge / Chromium，本机或远程）、Android（adb，本机 / 网络设备 / 远程 adb server）、Mac 桌面应用（agent-desktop，仅 macOS）、远程桌面（任意 VNC 服务端：macOS 屏幕共享 ARD 认证 / VNC 密码 / 无认证；macOS 另支持剪贴板与输入法自动切换）
- 平台：桌面端 macOS；命令行 macOS（Apple 芯片 / Intel）。发布只提供 macOS 版；代码本身不依赖 macOS 专有 API，其他平台可自行从源码构建
