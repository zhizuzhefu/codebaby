# codebaby

AI 交付的独立验收层，辅助人对 AI 交付的成果验收。

用 JSON 文件写下「发什么请求、点哪些按钮，应该得到什么结果」，codebaby 真的去跑一遍，告诉你通过还是失败。接口（HTTP / gRPC / WebSocket）、本机命令（exec）和界面（Web / Android / Mac 桌面应用 / 远程桌面 VNC）都能验收，界面验收的每一步都会截图留证。

有命令行，也有 macOS 桌面端，两边读写同一个项目目录。

[官网](https://apps.zhizuzhefu.com/codebaby/) · [下载安装](#下载安装) · [快速上手](#快速上手) · [最新版本](https://github.com/zhizuzhefu/codebaby/releases/latest)

![桌面端：左边是用例，中间编辑，右边是每一步的截图，下面是这次运行的结果](docs/images/desktop-web-steps.png)

## 适合谁用

- 让 AI 写后端或前端，想自己握有一套验收标准，不用逐行读代码的人
- 想把接口检查、界面检查放进 CI 的团队（`--report junit` 直接进测试面板；CI 机器是 Linux 时目前要从源码构建，见「放进 CI」）
- 需要给测试结果留证据的场合：请求响应记录、每一步的截图、可以直接转发的报告
- 还有一种次要的用法：同一套界面步骤加上循环和通知，就能盯着某个页面、手机里的某个界面，发现变化时提醒你（见下面「步骤里有重复」一条）；主线仍是验收，监控只是它的延伸，不是另一个产品

## 能做什么

**验收接口**

- HTTP / HTTPS、gRPC、WebSocket。gRPC 用服务端反射或 `.proto` 文件，不用生成代码；WebSocket 可以逐步发送、接收、断言
- 断言状态码、响应头，以及响应体里的任意字段
- 登录拿到的 token 之类的值可以存成变量，后面的用例直接用
- 环境：dev / test / prod 各有一套地址和账号；密钥放在不入库的本机文件里
- 把几个集合按顺序串成流程；一个用例可以按多组数据重复运行
- 流程之间可以有依赖：登录做成一个流程，业务流程用 `needs` 依赖它，登录态（Cookie、localStorage / sessionStorage、捕获的变量）沿用到后面所有步骤，不用每个流程重复登录；步骤的 `as` 切换用户，每个用户的登录态各自独立
- 从 OpenAPI / Swagger / Postman / cURL 导入现成的接口
- 本机命令（`exec`）：在用例里执行整行本机 shell 命令，验证缓存、数据库或文件副作用，退出码和 stdout / stderr 可直接断言与捕获（会执行本机命令，建议先 `--dry-run` 审阅；敏感凭据自动打码）

**验收界面**

- Web：直接驱动本机的 Chrome / Edge，不需要 Playwright 或 Node；也可以连 Docker、云端的远程浏览器
- Android：通过 adb 操作真机或模拟器，远程模拟器、云手机也可以
- Mac 桌面应用：通过 [agent-desktop](https://github.com/vercel-labs/agent-desktop) 读取系统无障碍树来操作，默认不抢焦点、不动鼠标
- 按人看到的样子找元素（名叫「登录」的按钮、标签是「手机号」的输入框），自动等元素就绪再操作，不用写 sleep
- 界面结构里读不到文字的页面（微信小程序、自绘控件、远程桌面）：按屏幕上看到的文字定位、断言、取值——对截图做文字识别（OCR），在本机完成，不调用大模型；Android 还能接管设备当前停着的页面，不重启应用
- 远程桌面（VNC）：内置 RFB 客户端连 macOS 屏幕共享或常见 VNC 服务端操作键鼠与剪贴板；命令行 `codebaby vnc` 支持 `--json` 结构化输出、动作后读屏与 `vnc session` 常驻会话复用连接
- 步骤里有重复（按次数 / 时长，满足条件提前结束）、条件分支、随机等待，发现目标或失败时发通知（本机通知、日志、webhook，不运行任何命令）：拿来做定时轮询、盯号源、盯上线状态
- 每一步自动截图，并框出点了哪里、验证了哪个元素；失败时另存页面、控制台、网络请求（Android 是界面结构和 logcat，Mac 桌面是无障碍树）
- Web 用例可以真实录屏（`--video`，ffmpeg，仅 macOS 本机）：运行结束产出过程包——视频、统一时间轴、可读日志、字幕与关键帧，secret 输入框在视频里打码，可直接交给 AI 复盘；格式有版本、有 JSON Schema
- HTML 报告是单个文件，截图已经嵌在里面，发给别人直接打开

**结果与协作**

- 命令行退出码就是结论，方便放进 CI；也可以输出 JSON 或 HTML 报告
- 一键导出结果给别人：桌面端「导出结果」（⌘E），命令行 `codebaby export`。默认是全部用例的最新结果，一份 HTML，每个用例都带描述、请求、响应和全部检查项（含实际值），Authorization、Cookie 等凭据一律打码，截图已嵌入，对方用浏览器直接打开；导出前会提示哪些用例没跑过、哪些结果已是旧的。API、Web、Android、Mac 桌面用例可以放进同一个流程，变量在各端之间传递，报告是一个整体：每个用例标出所属的端，多端混合时有按真实先后排列的时间线，失败现场（页面结构、控制台、网络请求、logcat）直接嵌在里面
- 保留运行历史，记录每次运行对应的代码提交；同一个提交上时过时不过的用例会标成「不稳定」
- 桌面端可以可视化地编辑用例、看响应和截图，每个操作都有对应的命令
- 所有对外连接可以统一走代理（socks5 / http），也可以一键关掉
- 判断通过与否不调用大模型，不消耗 token，同样的用例每次得到同样的结论
- 单个可执行文件，运行时不依赖其他软件

## 从 Postman 过来

只想日常调接口也可以：桌面端用表单构造请求（任意方法、查询参数、请求头；Body 支持 JSON、表单、form-data 文件上传、raw），发送后看状态码、耗时、响应体、响应头和等价的 cURL；环境变量、token 传递、Cookie、集合、批量运行都有，不用先学 JSON。

| Postman | codebaby |
|---------|-------------|
| Collection / Folder | 集合：`collections/` 下的目录，一个用例一个 JSON 文件 |
| Environment / Globals | 环境（dev / test / prod）与变量，写法同样是 `{{变量}}` |
| Tests 里的断言 | 「断言」页：状态码、响应头、响应体任意字段 |
| Pre-request / Tests 脚本 | 「脚本（进阶）」页：JS 脚本，API 与 `pm.*` 不同 |
| Collection Runner / Newman | 「运行全部」，命令行 `codebaby run` / `verify` |
| Import | 导入 cURL、Postman、OpenAPI / Swagger |
| Workspace 同步 | 用例是普通文件，用 git 共享和评审 |

## 运行起来是什么样

接口用例失败时，直接告诉你差在哪：断言了什么、期望什么、实际是什么。

![接口用例失败：期望 data.status 是 "paid"，实际是 "pending"](docs/images/desktop-api.png)

界面用例的每一步都有截图，红框是操作或验证的位置。运行后生成的 HTML 报告是单个文件，截图已经嵌在里面，发给同事或贴到工单里直接能看：

![HTML 报告：每一步一张截图](docs/images/report.png)

## 下载安装

在 [Releases](https://github.com/zhizuzhefu/codebaby/releases/latest) 下载安装包。文件名以该版本的附件为准，历史版本沿用发布时的命名。下表展示 `codebaby` 安装包的命名方式。

| 你要装的 | 下载 | 说明 |
|----------|------|------|
| macOS 桌面端 | `codebaby-<版本>.dmg` | 已签名并通过 Apple 公证，macOS 12 以上 |
| 命令行，macOS（Apple 芯片） | `codebaby-aarch64-apple-darwin.tar.gz` | |
| 命令行，macOS（Intel） | `codebaby-x86_64-apple-darwin.tar.gz` | |

每个安装包旁边有同名的 `.sha256` 文件，可以用来校验下载是否完整。目前只提供 macOS 版（桌面端与命令行）。

### 桌面端

打开 DMG，把 codebaby 拖进「应用程序」。桌面端自带命令行：在菜单里选「安装命令行工具」，终端里就能直接用 `codebaby` 命令。

### 命令行

在 Releases 下载适合你电脑的压缩包和同名校验文件，再进入下载目录。下面以 Apple 芯片 Mac 的 `codebaby` 安装包为例。

```bash
shasum -a 256 -c codebaby-aarch64-apple-darwin.tar.gz.sha256
tar -xzf codebaby-aarch64-apple-darwin.tar.gz
sudo mv codebaby /usr/local/bin/
codebaby --version
```

### 升级

从更名前的版本迁移时，请先手动安装 `codebaby`，再更新项目配置、运行历史目录及 CI 命令。Mac 桌面用例需要给 `codebaby.app` 重新授权。详见[迁移说明](docs/RELEASING.md#从更名前的版本迁移)。

桌面端会自动更新：启动时和运行期间每 6 小时在后台检查，发现新版本就自动下载并完整校验（SHA256、签名、团队、公证、能运行），退出时自动安装；手动「检查更新」下载完成后只有一个选项「安装并更新」（右下角状态栏的「安装并更新」也是点一下就装）。任何一步失败都保留当前版本。命令行运行 `codebaby upgrade`：独立安装的会下载、校验后替换自己，在 App 里的命令行走同一套自动更新；加 `--check` 只检查不安装。

### 从源码构建

需要 Rust（rustup）和 cmake：

```bash
cargo install --locked --path crates/codebaby-cli       # 命令行
make mac-app && make install-mac                            # macOS 桌面端，装到 /Applications
```

### 运行环境

- Web 用例需要本机装有 Chrome、Edge 或 Chromium（或者连接远程浏览器）
- Android 用例需要 [adb](https://developer.android.com/tools/releases/platform-tools)，以及一台开着调试的设备或模拟器
- Mac 桌面用例需要 `npm install -g agent-desktop`，并给运行 codebaby 的程序（终端 / codebaby.app）开启「辅助功能」（截图还需要「屏幕录制」）权限

`codebaby doctor` 会检查这些是否就绪。

## 快速上手

```bash
codebaby init --name myapi --base-url http://localhost:8080   # 生成项目到 ~/.codebaby/projects/myapi：dev / prod 环境、示例用例；被测服务地址写进 dev
cd ~/.codebaby/projects/myapi                               # 地址以后要改：codebaby vars set baseUrl <地址> -e dev
codebaby new case collections/orders 创建订单 -m post    # 新建一个用例
codebaby send collections/orders/01-创建订单.json --suggest   # 发一次，看真实响应，并给出断言建议
codebaby run                                             # 跑全部用例
codebaby open                                            # 在桌面端打开这个项目
```

已有接口的话：`codebaby new case <目录> --curl "curl …"` 可以把浏览器里复制的 cURL 变成用例，`codebaby import openapi.json` 可以导入 OpenAPI / Swagger / Postman 文件。

## 一个用例长什么样

一个 JSON 文件就是一个用例，放在 `collections/` 下，文件名顺序就是运行顺序。

```json case
{
  "name": "登录",
  "request": {
    "method": "POST",
    "url": "{{baseUrl}}/auth/login",
    "body": { "json": { "username": "{{username}}", "password": "{{password}}" } }
  },
  "expect": {
    "status": 200,
    "body": {
      "code": 0,
      "data.token": { "type": "string" }
    }
  },
  "capture": { "token": "data.token" }
}
```

这个用例向环境里配置的 `baseUrl` 加 `/auth/login` 发一个 POST，期望状态码是 200、响应体里 `code` 等于 0、`data.token` 是字符串，并把 `data.token` 存成变量 `token`，后面的用例写 `{{token}}` 就能用。

失败的时候，报告会直接写出差在哪：`body.code = 0 → 期望 0，实际 4030001`。

界面用例的写法类似，把请求换成一步一步的操作：

```json case
{
  "name": "登录后看到订单",
  "web": {
    "url": "{{webBase}}/login",
    "steps": [
      { "fill": { "label": "手机号" }, "value": "{{phone}}" },
      { "fill": { "label": "密码" }, "value": "{{password}}" },
      { "click": { "role": "button", "name": "登录" } },
      { "expect": { "role": "heading", "name": "我的订单" } }
    ]
  }
}
```

运行后，每一步都有一张截图，保存在 `.codebaby/runs/` 下；加上 `--report html` 会得到一份带截图时间线的单文件报告。Android 用例把 `web` 换成 `android`，写应用包名和操作步骤即可；Mac 桌面应用换成 `desktop`，写应用名称（如 `TextEdit`）。

## 放进 CI

`codebaby verify --plan` 先查看执行计划。用 `--workflow` 选定验收流程，可重复用 `--require-case` 指定必验文件。运行后，报告列出必验覆盖和未验原因。退出码 0 表示必验通过，1 表示用例失败，2 表示验收不完整。

```yaml
- run: codebaby verify --workflow smoke -e ci --report json > verify.json
```

被测服务需要由 CI 先启动。

### 给 CI 的测试面板用：JUnit XML

`--report junit` 把结果写成 JUnit XML 到标准输出（`run`、`workflow`、`verify` 都支持），GitLab、Jenkins、GitHub Actions 的测试面板直接读：断言不成立是 `failure`，连不上服务 / 界面步骤出错是 `error`，跳过是 `skipped`，一个目录一个 testsuite。

```bash
codebaby run --report junit > junit.xml        # 退出码照常：0 通过 / 1 有用例失败 / 2 无法完成
```

### Linux 上用

目前不提供 Linux 预编译包，Linux 上从源码构建：`cargo install --locked --path crates/codebaby-cli`（需要 Rust 和 cmake；只构建命令行，不含桌面端）。源码层面支持 Linux，但还没有在真实的 Linux 机器上验证过，遇到问题请到 [Issues](https://github.com/zhizuzhefu/codebaby/issues) 反馈。Linux 上接口（HTTP / gRPC / WebSocket）、Web（本机 Chrome / Chromium）和 Android（adb）用例理论上都能跑，屏幕文字识别（`ocr`）和 Mac 桌面应用用例只在 macOS 上可用。

## 和 AI 配合

让 AI 写用例的话，先让它读 `codebaby guide`，那是一页写法速查，读完就能写出能通过校验的用例。桌面端右上角「⋯」菜单里有「复制用例写法速查」，可以直接贴进对话。

`codebaby init` / `codebaby guide --init` 会自动按仓库类型写入精简 AI 规则（包含覆盖清单、禁止改 `expect` 迎合报错、证据驱动交付等铁律）：
- **独立测试仓库**：写入根目录 `AGENTS.md` 和 `CLAUDE.md`
- **用户目录（默认）**：`codebaby init --name <项目>` 建到 `~/.codebaby/projects/<项目>`（`CODEBABY_HOME` 可改根目录），按独立仓写 `AGENTS.md` 和 `CLAUDE.md`。在业务 Git 仓库里不写路径直接 `codebaby init`，也会改建到这里，仓库里不会多出任何文件
- **业务 Git 仓库**（需要放进仓库时显式写路径，如 `codebaby init e2e`）：自动写入 `<git 根>/.claude/rules/codebaby.md`，绝不触碰业务仓库原有的 `CLAUDE.md` / `AGENTS.md`，并对 `.gitignore` 幂等补齐 `.codebaby/` 和 `envs/*.local.json`

AI 写完之后，按 `codebaby fmt --fix` → `codebaby validate --report json` → `codebaby verify --plan` → `codebaby verify --report json` 闭环验收。

## 文档

文档随程序一起安装，版本始终和你装的一致：`codebaby guide <主题>`。同样的内容在 [docs/guide](docs/guide/)：

| 想了解 | 主题 |
|--------|------|
| 断言怎么写 | [expect](docs/guide/expect.md) |
| 把登录的 token 传给后面的用例 | [capture](docs/guide/capture.md)、[auth](docs/guide/auth.md) |
| 变量与环境 | [vars](docs/guide/vars.md)、[env](docs/guide/env.md) |
| 多个用例串成流程、按多组数据运行 | [flow](docs/guide/flow.md)、[data](docs/guide/data.md) |
| gRPC / WebSocket | [grpc](docs/guide/grpc.md)、[ws](docs/guide/ws.md) |
| 本机命令（exec） | [exec](docs/guide/exec.md) |
| Web / Android / Mac 桌面 / 远程桌面验收 | [web](docs/guide/web.md)、[android](docs/guide/android.md)、[desktop](docs/guide/desktop.md)、[vnc](docs/guide/vnc.md) |
| Web 录屏与过程包 | [video](docs/guide/video.md)、[process-package](docs/guide/process-package.md) |
| 代理 | [proxy](docs/guide/proxy.md) |
| 全部命令 | [cli](docs/guide/cli.md)，或 `codebaby --help` |

## 参与开发

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

项目结构见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)。发现问题或有建议，欢迎提 [Issue](https://github.com/zhizuzhefu/codebaby/issues)。

## 许可

[MIT](LICENSE)
