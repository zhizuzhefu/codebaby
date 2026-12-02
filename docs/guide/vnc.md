# 远程桌面（VNC）验收

> `codebaby guide vnc` · 桌面端：「新建用例」后把协议切到「远程桌面（VNC）」，地址栏写远端名字，「读取元素」= 识别远端屏幕上的文字

经 VNC（RFB 协议，codebaby 自带的 rkvm 客户端）连上**任何开了屏幕共享 / VNC 的机器**，看远端屏幕、动远端键鼠，相当于软件版 IP-KVM：
macOS「屏幕共享」、Linux（x11vnc / TigerVNC / wayvnc）、Windows（TightVNC / UltraVNC）、虚拟机控制台（QEMU / VirtualBox）都行。被测机器上不用装任何东西。

- 远端没有界面结构可读：**只能按屏幕上看到的文字定位**（`ocr`，识别在运行 codebaby 的这台机器上完成，不调用大模型）
- 点击、输入、按键都发到远端（真实键鼠事件），**不动本机的鼠标键盘**
- 每一步自动截远端整屏，失败时另存原始分辨率的整屏 `screen.png`
- 「画面稳定」由服务端推送的变化区域判断：连续 300ms 没有变化才截图 / 识别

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
| `{"type": "…"}` | 往当前焦点输入，逐字发送（见下方「文字输入」）：英文、数字、符号按真实按键发，**远端要处于英文输入状态**；中文等其他字符直接送入，不经过输入法 |
| `{"press": "Meta+f"}` | 按键 / 快捷键：`Enter` / `Escape` / `Tab` / `Backspace` / `ArrowDown` / `F5` / `Meta+s`（mac 的 ⌘）/ `Control+Shift+z` |
| `{"swipe": "up"}` | 在最近一次点击的位置滚动一段，方向写手指移动的方向（与 Android 一致：up = 内容往下翻）。macOS 屏幕共享一格只有约 1 像素，滚 300 格（约 230 像素，用时约 2 秒）；其他 VNC 服务滚 5 格 |

每个动作之后先等动作引起的画面变化（最多 0.7 秒），再等画面连续 300ms 不变，然后截图、执行下一步；应用启动这类更慢的反应用 `waitFor` 等。

等待、断言、捕获、循环、条件、通知与其他端相同（`guide web` / `guide control`）。

不支持：`launch` / `stop` / `goto` / `back` / `select`——远端只有屏幕和键鼠，用快捷键或点击完成（macOS 打开应用：`Meta+Space` → 输入应用名 → `Enter`）。

## 文字输入

只用 VNC 协议本身，不调用 ssh 等外部程序，远端不用做任何配置：

- **英文、数字、符号**按真实按键发送，和接一块物理键盘一样会经过远端的输入法。远端是中文输入法时，字母会被拼成汉字：**测试机请切到英文输入（ABC）**，或在用例开头用快捷键切换。codebaby 不会替你按 Shift（拼音输入法下单独按 Shift 会切换中英文）
- **中文、é 等其他字符**按 Unicode 发送，直接送进输入框，不经过输入法，不受输入法状态影响
- macOS 屏幕共享不处理 VNC 剪贴板（标准与扩展剪贴板都不支持），所以不走剪贴板粘贴

## 定位

只有 `ocr` 一种（写法见 `guide ocr`）：`exact` / `nth` / `region`（只在屏幕的这一块里找，0~1 比例）/ `row`（和某行文字在同一横排）/ `fuzzy`。
坐标是远端帧缓冲像素，截图 1:1，不用换算。

不知道怎么写？先看远端屏幕上有什么：

- `codebaby vnc snapshot mini`：整屏截图 + 识别到的每一行文字与可直接粘贴的 ocr 定位
- `codebaby vnc probe mini`：只连接，报告 RFB 版本、认证方式、分辨率、连接用时

## 条件与捕获

页面条件写 `{"title": "…"}` = 远端桌面名称包含。`capture` 的内置来源写 `"desktop"`（桌面名称）/ `"host"`（地址），或一个 `ocr` 定位。
`expect.body` 是结束时的 `{"host": …, "desktop": …}`；远程桌面没有状态码。

## 单步操作（命令行当 KVM 用）

每条命令连上远端、做一步、等画面稳定、截一张整屏图（路径打印出来），适合在终端里或让 AI 一步步探索远端：

| 命令 | 作用 |
|------|------|
| `codebaby vnc click mini --text 发送 [--nth 1]` | 点击屏幕文字；`--at 1200,860` 按坐标；`--double` 双击，`--right` 右键 |
| `codebaby vnc move mini --text 设置` | 移动鼠标（悬停） |
| `codebaby vnc type mini "你好"` | 往当前焦点输入 |
| `codebaby vnc press mini Meta+Space` | 按键 / 快捷键 |
| `codebaby vnc scroll mini up --notches 3 --at 800,600` | 滚轮 |
| `codebaby vnc drag mini --from 100,200 --to 600,200` | 按住左键拖动 |

## 注意

- **安全**：ARD 认证只加密账号密码，画面和键鼠是明文传输的。只在局域网 / Tailscale 这类可信网络里用，跨公网请自己先建好加密通道（VPN，或在终端里做端口转发）
- **代理**：VNC 连接和 HTTP / 浏览器 / adb 走同一条代理规则（`guide proxy`），支持 SOCKS5 与 HTTP CONNECT 代理；本机地址与 `noProxy` 里的主机 / 网段（如 `192.168.0.0/16`）直连。远端在局域网而代理在外网时，记得把局域网网段加进 `noProxy`，否则连接会绕到代理上去。`vnc probe` 会显示实际是直连还是经代理
- 编码只用 Raw（不压缩），局域网里很快；5K 屏首帧约 60MB，跨网会慢
- 远端没接显示器时分辨率可能很低甚至黑屏：接 HDMI 欺骗器或在远端设置虚拟显示器；远端要关掉睡眠和屏保
- 同一时间不要手动操作同一块远端屏幕，用例按顺序执行
- 快捷键发给远端**当前前台**的应用：`Meta+w` / `Meta+q` 之前先用 `if` + `{"ocr": "应用名", "region": …}` 确认菜单栏上的前台应用，别误关其他应用的窗口
- 小字号的中文在全角标点处可能被识别成两行：断言写其中一段（`"远程桌面"`），要整行取值用 `{"ocr": "*", "row": "远程桌面"}`
- macOS 新版本还提供 33 / 35 / 36 几种 Apple 私有认证，codebaby 只用 30（ARD）；远程管理关掉「VNC 旧式密码」不影响
