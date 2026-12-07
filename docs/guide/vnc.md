# 远程桌面（VNC）验收

> `codebaby guide vnc` · 桌面端：「新建用例」后把协议切到「远程桌面（VNC）」，地址栏写远端名字，「读取元素」= 识别远端屏幕上的文字

经 VNC（RFB 协议，codebaby 自带的 rkvm 客户端）连上**任何开了屏幕共享 / VNC 的机器**，看远端屏幕、动远端键鼠，相当于软件版 IP-KVM：
macOS「屏幕共享」、Linux（x11vnc / TigerVNC / wayvnc）、Windows（TightVNC / UltraVNC）、虚拟机控制台（QEMU / VirtualBox）都行。被测机器上不用装任何东西。

- 远端没有界面结构可读：**只能按屏幕上看到的文字定位**（`ocr`，识别在运行 codebaby 的这台机器上完成，不调用大模型）
- 点击、输入、按键都发到远端（真实键鼠事件），**不动本机的鼠标键盘**
- 每一步自动截远端整屏，失败时另存原始分辨率的整屏 `screen.png`
- 「画面稳定」由服务端推送的变化区域判断：连续 300ms 没有变化才截图 / 识别
- 画面用 ZRLE / zlib 无损压缩传输（不用有损编码，文字识别要原样像素）
- macOS 屏幕共享额外支持（苹果的 3.889 扩展）：**读写远端剪贴板**、**自动切换输入法打英文**、按距离精确滚动

## 配置远端

在 `codebaby.json` 的 `vnc.hosts` 里给远端起个名字。**codebaby 不保存账号密码**：账号密码放在你自己的环境变量里，配置里只写变量名。

先在 shell 配置（`~/.zshenv`，每个 zsh 都会读）里设置，然后重新打开终端：

```sh
export VNC_MINI_USERNAME='mac 的登录账号'
export VNC_MINI_PASSWORD='mac 的登录密码'
```

```json project
{
  "version": 1,
  "vnc": {
    "hosts": {
      "mini": {
        "address": "192.168.1.20",
        "usernameEnv": "VNC_MINI_USERNAME",
        "passwordEnv": "VNC_MINI_PASSWORD"
      }
    }
  }
}
```

| 字段 | 作用 |
|------|------|
| `address` | `主机[:端口]`，缺省端口 5900；`主机:1` 这样小于 100 的按显示号算（= 5901） |
| `usernameEnv` / `passwordEnv` | 账号、密码所在的**环境变量名**（只写名字，不写值）。连接时才读取，不进报告和日志；变量没设置时报错并告诉你是哪个。macOS 屏幕共享（ARD 认证）= mac 的登录账号密码；其他 VNC 服务（VNC 密码认证）只配 `passwordEnv` |
| `auth` | `ard` / `vnc` / `none`，缺省按账号密码自动选：有账号 → ARD，只有密码 → VNC 密码，都没有 → 无认证 |
| `keyboard` | `mac`（⌘ 快捷键，粘贴 `Meta+v`）/ `pc`（粘贴 `Control+v`），缺省按服务端判断（macOS 屏幕共享 = mac） |

用例里也可以直接写 `"host": "10.0.0.8:5901"`，账号密码取环境变量 `CODEBABY_VNC_USER` / `CODEBABY_VNC_PASSWORD`（没设置 = 不带账号密码连接）。

从程序坞 / Finder 打开的桌面端也能用：进程里没有这个变量时，会问一次你的登录 shell（读 `~/.zshenv` / `~/.zshrc` 里 export 的值）。

macOS 上开启：系统设置 → 通用 → 共享 → 打开「屏幕共享」（或「远程管理」），允许要登录的用户。

## 一个完整的用例

```json case
{
  "name": "远端 mac 上打开备忘录并新建一条（英文系统，菜单栏显示 Notes）",
  "vnc": {
    "host": "mini",
    "timeout": "15s",
    "steps": [
      { "press": "Meta+Space" },
      { "type": "Notes" },
      { "press": "Enter" },
      { "waitFor": { "ocr": "Notes", "region": { "x": 0, "y": 0, "w": 0.3, "h": 0.03 } } },
      { "press": "Meta+n" },
      { "type": "来自 codebaby 的远程备忘" },
      { "expect": { "ocr": "来自 codebaby" }, "capture": { "firstLine": { "ocr": "*", "row": "来自 codebaby" } } },
      { "screenshot": "新备忘录" }
    ]
  }
}
```

## 步骤

| 步骤 | 作用 |
|------|------|
| `{"click": {"ocr": "发送"}}` | 点击屏幕上这段文字的中心（左键单击） |
| `{"hover": {"ocr": "…"}}` | 鼠标移过去（悬停） |
| `{"longPress": {"ocr": "…"}}` | 按住左键 0.8 秒 |
| `{"fill": {"ocr": "…"}, "value": "…"}` | 点进去 → 全选（⌘A / Ctrl+A）→ 输入，替换原内容 |
| `{"type": "…"}` | 往当前焦点输入，逐字发送（见下方「文字输入」）：中文等字符直接送入；英文、数字、符号按真实按键发，macOS 上远端是拼音这类输入法时自动切到英文键盘、打完切回 |
| `{"press": "Meta+f"}` | 按键 / 快捷键：`Enter` / `Escape` / `Tab` / `Backspace` / `ArrowDown` / `F5` / `Meta+s`（mac 的 ⌘）/ `Control+Shift+z` |
| `{"swipe": "up"}` | 在最近一次点击的位置滚动一段，方向写手指移动的方向（与 Android 一致：up = 内容往下翻）。macOS 屏幕共享按距离滚屏幕高度的三分之一；其他 VNC 服务滚 5 格滚轮 |

每个动作之后先等动作引起的画面变化（最多 0.7 秒），再等画面连续 300ms 不变，然后截图、执行下一步；应用启动这类更慢的反应用 `waitFor` 等。

等待、断言、捕获、循环、条件、通知与其他端相同（`guide web` / `guide control`）。

不支持：`launch` / `stop` / `goto` / `back` / `select`——远端只有屏幕和键鼠，用快捷键或点击完成（macOS 打开应用：`Meta+Space` → 输入应用名 → `Enter`）。

## 文字输入

只用 VNC 协议本身，不调用 ssh 等外部程序：

- **中文、é、emoji 等**按 Unicode 发送，直接送进输入框，不经过输入法，不受输入法状态影响。所以**远端不需要装中文输入法也能打中文**
- **英文、数字、符号**按真实按键发送，和接一块物理键盘一样会经过远端的输入法。codebaby 不会替你按 Shift（拼音输入法下单独按 Shift 会切换中英文）
- **macOS 自动切换输入法**：屏幕共享会告诉 codebaby 远端当前的输入法。要打英文而远端是拼音、微信输入法这类输入法时，codebaby 按 ⌃Space（「选择上一个输入法」）切到英文键盘（ABC / US），打完再切回原来的输入法，每一步都等远端确认。需要远端：启用了一个英文键盘，且「系统设置 → 键盘 → 键盘快捷键 → 输入法」里的快捷键开着（系统缺省就是开的）；切不过去时会报错说明原因，不会打出乱码
- 其他 VNC 服务端看不到远端输入法：打英文前远端要处于英文输入状态

**推荐：专门跑自动化的机器只留英文键盘（ABC）一个输入法。** 中文照样能打（见第一条），也不用来回切换，最快最稳。
需要测试输入法本身的行为（候选词、联想）时，才在那台机器上装中文输入法。

## 剪贴板

macOS 屏幕共享的剪贴板（苹果私有扩展，UTF-8，中文、多行都行）：

- 取值：`"capture": {"orderNo": "clipboard"}`，取远端剪贴板里的文本存为变量。典型用法：在远端选中文字 → `{"press": "Meta+c", "capture": {"orderNo": "clipboard"}}` → 后面的步骤 / 用例用 `{{orderNo}}`
- 命令行：`codebaby vnc clipboard mini` 打印远端剪贴板；`codebaby vnc clipboard mini --set "文字"` 写入（写完读回确认）

其他 VNC 服务端只支持标准剪贴板（Latin-1，只能读到远端主动推过来的）。

## 定位

只有 `ocr` 一种（写法见 `guide ocr`）：`exact` / `nth` / `region`（只在屏幕的这一块里找，0~1 比例）/ `row`（和某行文字在同一横排）/ `fuzzy`。
坐标是远端帧缓冲像素，截图 1:1，不用换算。

不知道怎么写？先看远端屏幕上有什么：

- `codebaby vnc snapshot mini`：整屏截图 + 识别到的每一行文字与可直接粘贴的 ocr 定位
- `codebaby vnc probe mini`：只连接，报告协议（是否走 macOS 扩展）、认证方式、分辨率、连接方式、首屏大小与画面编码、远端当前输入法

## 条件与捕获

页面条件写 `{"title": "…"}` = 远端桌面名称包含。`capture` 的内置来源写 `"desktop"`（桌面名称）/ `"host"`（地址）/ `"clipboard"`（远端剪贴板文本），或一个 `ocr` 定位。
`expect.body` 是结束时的 `{"host": …, "desktop": …}`；远程桌面没有状态码。

## 单步操作（命令行当 KVM 用）

每条命令连上远端、做一步、等画面稳定、截一张整屏图（路径打印出来），适合在终端里或让 AI 一步步探索远端：

| 命令 | 作用 |
|------|------|
| `codebaby vnc click mini --text 发送 [--nth 1]` | 点击屏幕文字；`--at 1200,860` 按坐标；`--double` 双击，`--right` 右键 |
| `codebaby vnc move mini --text 设置` | 移动鼠标（悬停） |
| `codebaby vnc type mini "你好"` | 往当前焦点输入 |
| `codebaby vnc press mini Meta+Space` | 按键 / 快捷键 |
| `codebaby vnc scroll mini up --at 800,600 [--distance 400]` | 滚动：macOS 按距离（点，缺省屏幕三分之一）；`--notches 3` 按滚轮格数 |
| `codebaby vnc clipboard mini [--set 文字]` | 读 / 写远端剪贴板 |
| `codebaby vnc drag mini --from 100,200 --to 600,200` | 按住左键拖动 |

## 给 AI / 脚本调用

所有 `codebaby vnc` 子命令支持统一的结构化参数与退出码，适合大模型或脚本分步探屏、操作与确认结果：

- `--json`：输出单个 JSON 文档（字段见下表）。操作类命令（`click` / `move` / `type` / `press` / `scroll` / `drag`）加上 `--json` 时，默认在动作稳定后自动做一次 OCR，把屏幕文字放进 `screen`。
- `--timeout <时长>`：连接、首帧、剪贴板等待超时，缺省 `15s`（人话时长如 `5s` / `500ms`；`session stop` / `session status` 只读本机会话目录，不连远端，没有 `--timeout`）。
- `--no-session`（除 `probe` 和 `session` 外）：跳过已有会话，强制直连远端。`probe` 固定直连，用于探测一次新连接。
- `--no-ocr`：`snapshot` 时只截图不做文字识别；操作类加 `--json` 时跳过动作后 OCR（不返回 `screen` 与 `screenNote`）。不带 `--json` 的文本模式本来就不做动作后 OCR。
- OCR 平台说明：OCR 仅在 **macOS** 上可用。在非 macOS 平台上，动作类 `--json` 仍正常返回（退出码 `0`），不输出 `screen`，并在 `screenNote` 中写明原因；带 `--text` 按文字定位会失败并返回退出码 `1`。

### 典型调用序列

```bash
# 1. 启动常驻会话（密码只从当前进程环境变量读取，例如 CODEBABY_VNC_PASSWORD）
codebaby vnc session start mini --json

# 2. 整屏截图并识别文字，读取 elements[].name 与 elements[].locator
codebaby vnc snapshot mini --json

# 3. 执行单步操作并直接从返回的 screen.elements 确认界面变化
codebaby vnc click mini --text 发送 --json

# 4. 出错时按退出码（0–7）与 error.kind / error.message 处理；结束后停掉会话
codebaby vnc session stop mini --json
```

### 会话模式（`vnc session`）

开启会话后，常驻后台进程持有一条 VNC 连接，后续同一目标的 `codebaby vnc …` 子命令会自动经 Unix socket 复用它（`session: true`），省去每次重连、认证与等首屏的时间：

- `codebaby vnc session start <host> [-e ENV] [--idle 10m] [--timeout 15s] [--json]`：连上远端并完成认证后返回（已有存活会话直接复用，`sessionInfo.reused = true`）。`--idle` 允许 `1s`–`24h`，缺省 `10m`；会话期间后续调用沿用启动时的 `--timeout`。
- `codebaby vnc session stop <host> [-e ENV] [--json]` / `codebaby vnc session stop --all [-e ENV] [--json]`：停止指定或全部会话；没有运行中的会话时也返回退出码 `0` 并提示「没有运行中的会话」。
- `codebaby vnc session status [host] [-e ENV] [--json]`：列出运行中的会话，顺带清理已退出进程的残留文件。
- 凭据与权限：凭据只从 `session start` 进程当时的环境变量读取并留在会话进程内存中，不写入命令行参数、元数据 JSON、socket 报文或日志；后续命令无需再传密码环境变量。会话目录位于 `<CODEBABY_HOME>/run/vnc/`（路径达 100 字节上限时回退到 `/tmp/codebaby-<uid>/vnc/`），目录权限要求 `0700`（属主为当前用户且非符号链接），`<key>.sock` 与 `<key>.json` 为 `0600`；权限宽于 `0700` 或属主不符时直接报退出码 `7`（`session`），不会自动修改。
- 串行、清理与平台限制：会话进程单线程处理 socket 请求，并发调用自动排队。空闲超时、收到 `stop` 或异常退出时，会话结束后 `.sock` 和 `.json` 会删除，会话目录允许保留空的 `<key>.lock` 文件（用于避免会话竞争）；若进程崩溃留下残留，下次调用会自动清理 `.sock` 和 `.json` 并按直连或重启恢复。会话模式只支持 **macOS / Linux**，**Windows 不支持会话模式**（调用 `session start` 返回退出码 `7` / `session`）。

### `--json` 输出字段

| 字段 | 类型 | 出现在 | 含义 |
|------|------|--------|------|
| `ok` | bool | 全部 | 是否成功 |
| `command` | string | 全部 | `probe` / `snapshot` / `click` / `move` / `type` / `press` / `scroll` / `clipboard` / `drag` / `session-start` / `session-stop` / `session-status` |
| `host` | string | 全部 | 命令行里写的 host |
| `session` | bool | 全部 | 本次是否经会话执行 |
| `elapsedMs` | number | 全部 | 本次耗时（毫秒） |
| `action` | string | 操作类、`clipboard --set` | 动作说明，与文本模式 `✔` 后文字一致（`clipboard --set` 为写入并读回确认的字符数；`type` 只写字符数，不回显内容） |
| `point` | `{x,y}` | `click`、`move` | 实际操作的帧缓冲坐标 |
| `screenshot` | string | 操作类、`probe`、`snapshot` | 动作后整屏 PNG 的绝对路径；`snapshot` 开 OCR 时为标注后的 JPG |
| `location` / `title` / `elements` | string / array | 仅 `snapshot` | 与旧 `snapshot --json` 同名同结构（平铺到顶层）；`elements` 每项含 `kind` / `name` / `locator` / `states` / `rect` |
| `screen` | object | 操作类（默认开 OCR） | 动作后的 OCR（`UiSnapshot`）：`elements` 每项含 `kind` / `name` / `locator` / `states` / `rect`，`screenshot` 为标注图路径 |
| `screenNote` | string | 操作类 | `screen` 缺省的原因（平台不支持 OCR、识别失败）；`--no-ocr` 时不输出 |
| `clipboard` | string | `clipboard` | 读到或 `--set` 写入后读回的文本 |
| `probe` | object | `probe` | `name`、`address`、`serverVersion`、`dialect`、`security`、`offered`、`width`、`height`、`nativeBpp`、`nativeDepth`、`keyboard`（`mac` / `pc`）、`via`、`connectMs`、`bytes`、`encodings`、`inputSource` |
| `sessionInfo` | object | `session-start`、`session-stop <host>` | `key`、`pid`、`socket`、`host`、`address`、`env`、`idleSecs`、`startedAtMs`、`reused` |
| `sessions` | array | `session-status`、`session-stop --all` | `sessionInfo` 对象数组 |
| `notes` | string[] | 任意 | 重连提示、「没有运行中的会话」等附注 |
| `error` | object | `ok=false` | `{kind, code, message}`，`code` 与进程退出码相等 |

### 退出码

无论是否带 `--json`，进程退出码一致（不带 `--json` 时错误打印到 stderr 的 `错误: …`，stdout 为空）：

| 退出码 | kind | 含义 |
|--------|------|------|
| 0 | — | 成功 |
| 1 | `failed` | 其他运行时错误：远端不支持的操作（如非 macOS 按距离滚动）、剪贴板读回不一致、本平台不支持 OCR 却用了 `--text`、写截图失败 |
| 2 | `usage` | 参数 / 用法错误：clap 解析错误；没写 `--text` / `--at`；滚动方向不对；host 为空、不在 `vnc.hosts` 里、地址或端口写错、地址里变量没有值；`--timeout` / `--idle` 写错 |
| 3 | `connect` | 连不上：拒绝连接、DNS 失败、端口上不是 VNC、连接中途断开 |
| 4 | `auth` | 认证失败、服务端要求密码却没给、`passwordEnv` / `usernameEnv` 指定的环境变量没设置 |
| 5 | `notFound` | `--text` 没找到、`--nth` 超出、同一文字多处却没写 `--nth` |
| 6 | `timeout` | 握手 / 首帧 / 剪贴板回复等超时（TCP 连接阶段超时归 6） |
| 7 | `session` | 会话相关：起不来、目录不安全、socket 路径过长、会话进程中途退出、本平台不支持会话 |

## 注意

- **安全**：ARD 认证只加密账号密码，画面和键鼠是明文传输的。只在局域网 / Tailscale 这类可信网络里用，跨公网请自己先建好加密通道（VPN，或在终端里做端口转发）
- **代理**：VNC 连接和 HTTP / 浏览器 / adb 走同一条代理规则（`guide proxy`），支持 SOCKS5 与 HTTP CONNECT 代理；本机地址与 `noProxy` 里的主机 / 网段（如 `192.168.0.0/16`）直连。远端在局域网而代理在外网时，记得把局域网网段加进 `noProxy`，否则连接会绕到代理上去。`vnc probe` 会显示实际是直连还是经代理
- 画面压缩是无损的：桌面是照片壁纸时压缩率不高（实测 1080p 首屏 ZRLE 3.9MB、zlib 4.8MB、不压缩 8.3MB），之后只传变化的区域。跨网慢时把远端壁纸换成纯色
- 远端没接显示器时分辨率可能很低甚至黑屏：接 HDMI 欺骗器或在远端设置虚拟显示器；远端要关掉睡眠和屏保
- 同一时间不要手动操作同一块远端屏幕，用例按顺序执行
- 快捷键发给远端**当前前台**的应用：`Meta+w` / `Meta+q` 之前先用 `if` + `{"ocr": "应用名", "region": …}` 确认菜单栏上的前台应用，别误关其他应用的窗口
- 小字号的中文在全角标点处可能被识别成两行：断言写其中一段（`"远程桌面"`），要整行取值用 `{"ocr": "*", "row": "远程桌面"}`
- macOS 新版本还提供 33 / 35 / 36 几种 Apple 私有认证，codebaby 只用 30（ARD）；远程管理关掉「VNC 旧式密码」不影响
- macOS 扩展的消息格式苹果没有公开，依据的是公开的逆向测量（[remotex 的 apple-vnc-889.md](https://github.com/andrewtheguy/remotex/blob/main/docs/apple-vnc-889.md)，MIT）在真机上验证过；其中切换输入法的私有消息实测不生效，所以改用系统快捷键。macOS 升级后如有异常，先用 `codebaby vnc probe` 看协议是否还是 3.889
