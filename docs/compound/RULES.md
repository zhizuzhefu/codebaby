# 项目规则（dev-ce-sdd 沉淀）
> 写 spec、实现、审查时都会读这份文件。违反任何一条按 Important 处理。保持精简，越多越没人读。

## 提交

- R-da23 提交后的源文件必须自己能编译：括号和 match 要在这次 diff 的结果里闭合、穷尽，不能靠工作区里没进提交的半截来补。来源：docs/compound/solutions/verify/2026-12-02-clean-tree-check.md · 2026-12-02

## 命令行

- R-7eaf 新增命令行选项时，所有生成等价命令行的地方（各入口各有一份，以全仓搜索为准）都要同步改并加断言，不能只改请求对象上的那一处。来源：08a6daa · 2026-12-15

## 验证

- R-0a56 并行任务、干净树验证和审查各用独立的 CARGO_TARGET_DIR，不要多个 worktree 共用一个，否则集成测试会跑到别的分支的二进制。来源：docs/compound/solutions/verify/2026-12-02-clean-tree-check.md · 2026-12-06
- R-214a 「输出不含某敏感值」的否定断言，必须配同一夹具里的肯定断言（脱敏标记出现），证明该路径确实带出了敏感值。来源：docs/compound/solutions/report/2026-12-06-redaction-exits.md · 2026-12-06

## 报告与打码

- R-8a08 新增或改动报告、导出、终端、`-o` 落盘、history 的输出字段时，每个会带出请求、响应或变量内容的出口都要经过 mask.rs 的打码，不能只改已知的那一处；落盘前先对内容整体脱敏，再做凭据替换。来源：docs/compound/solutions/report/2026-12-06-redaction-exits.md · 2026-12-06
- R-9112 不要把整段错误文本直接传给单 URL 脱敏函数；须按 UTF-8 字符边界逐个抽取 URL 片段后再脱敏，避免吞掉正文或漏脱敏，也不要用字节下标切分含多字节标点的文本。来源：docs/compound/solutions/report/2026-12-11-proxy-url-redaction.md · 2026-12-11
- R-acec 打码必须发生在截断、转义、换行折叠等任何字符串变换之前，变换之后的文本整串匹配不到 secret。来源：d843bf1 · 2026-12-15
- R-cfd3 对外发布、需向前兼容的过程包契约 schema 必须对读方开放（允许未知字段、枚举可扩展），严格性由「schema 键集合等于序列化键集合」的测试保证，不照搬项目配置 schema 的封闭写法。来源：948e5ea · 2026-12-15
- R-b67e 对可能带非 JSON 前缀的文本（流式正文、分片帧、拼接串或断言展示串）按字段名打码时，不要只走要求以 `{`/`[` 开头的文本打码入口，须叠加内嵌 JSON 敏感字段扫描，且截断转义串匹配要覆盖行首无前缀情形。来源：docs/compound/solutions/report/2026-12-06-redaction-exits.md · 2026-12-24

## 录屏与视频

- R-9a30 录屏模式下有头 Chrome 的截图参数必须与非录屏逐字一致，不得加 clip、scale 或设备像素比模拟；录屏中的页内保护（隐藏明文）不得靠文档级注入样式，须在页面内容所在的根（含 Shadow DOM）生效且不依赖脚本插入的 style。来源：docs/compound/solutions/video/2026-12-15-headed-chrome-recording.md · 2026-12-15
- R-6e9f 录像成片改名或发布前必须先判定打码与跟踪是否失败，不能先改名再判；任何会让未打码录像保留下来的路径都要有对应测试。来源：docs/compound/solutions/video/2026-12-15-headed-chrome-recording.md · 2026-12-15
- R-4ba4 录像与事件的时间对齐以停止时刻减成片时长为锚点，不用启动时刻；判断录像是否完整以 mp4 头能否解析为准，不以 ffmpeg 是否退出为准。来源：docs/compound/solutions/video/2026-12-15-ffmpeg-avfoundation-quirks.md · 2026-12-15
- R-535e 录制启动时（rec.start 之前）就登记原始录像路径并置「需要后处理」，启动失败再复位；不要等算出涂黑区间或打码结果才置位，否则中断时原始未打码录像会被留下。来源：docs/compound/solutions/video/2026-12-16-ffmpeg-expr-limit-and-empty-scene.md · 2026-12-16

## 协议

- R-d3bd 新增或调整协议时，一并检查所有非穷尽的协议判断（用状态码推算是否有响应、按原始 JSON 字段改写旧写法，以及表单保存时协议分支后的共享字段写回），不要只补穷尽 match。来源：docs/compound/solutions/protocol/2026-12-07-add-protocol-checklist.md · 2026-12-07

## 进程与信号

- R-9076 Unix 子进程设独立进程组时，调用它的 CLI 入口必须接管中断信号并取消进程组；安装信号处理器前先查旧处理方式，保持已被忽略的信号（SIG_IGN）不被覆盖；宽限终止进程组时无论直接子进程是否已退出，都要在回收 PID 前强杀整组兜底。来源：docs/compound/solutions/process/2026-12-07-process-group-and-sig-ign.md · 2026-12-11

## 路径

- R-eb6d 查找项目根或调用 canonicalize 前，先把相对路径按当前工作目录转为绝对路径并将空路径兜底为当前目录，不要把未绝对化的相对路径直接传给向上退父目录的根查找函数。来源：7cc3a06 · 2026-12-11

## Web

- R-343a Web 的文字、占位文字、testId 和 css，在行内容器里必须按页面脚本命中的元素选目标，不能改成按无障碍角色筛选；查找根既不是元素也不是文档时先升到父元素，元素根自己满足条件时选择器结果要包含它。来源：docs/compound/solutions/web/2026-12-02-within-dom-not-role.md · 2026-12-02
- R-40d3 Web 一次滚动要让页面收到完整滚轮，但净位移只保留一截；不要把同一截位移再完整滚一遍，只补滚轮没吃掉的差值。来源：docs/compound/solutions/web/2026-12-02-wheel-scroll-remainder.md · 2026-12-02

## Desktop

- R-86ba Desktop 端在状态分发函数里新增需节流的高频事件分支时，必须在该分支提前 return 跳过末尾的无条件重绘通知；GPUI 中嵌套在可点击父容器内的子控件，点击回调首行须调用 stop_propagation 阻止冒泡误触父动作。来源：28050ab、f60b97c · 2026-12-24
