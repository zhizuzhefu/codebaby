# 过程包分析说明（codebaby.process/1）

这个目录是 codebaby 一次运行的过程包（格式 `codebaby.process/1`）。请你作为复核者读包，
按下面的要求输出**一份 JSON**（格式 `codebaby.process-analysis/1`）。

你的结论只是「建议 + 证据时间戳」，**不改变** codebaby 对用例的判定（通过 / 失败以 codebaby 为准）。

## 包里有什么

| 文件 | 用途 |
|---|---|
| `trace.jsonl` | **唯一事实源**。每行一个 JSON：首行 `run`（运行信息），之后是 `case`（用例）与 `step`（界面步骤），带 `wall_ms`（墙钟）与 `video_ms`（视频里的毫秒位置） |
| `manifest.json` | 录制参数、视频段、录制缺口（`gaps`）、遮挡时段（`occlusions`）、打码区域（`masks`）、整帧涂黑区间（`blackouts`，旧版本的包可能没有）、关键帧概况、备注（`notes`） |
| `process.md` | 由 trace 渲染的可读日志（与 trace 一致；有出入时以 trace 为准）；有涂黑区间时含「涂黑时段」节，与其有重叠的步骤在说明列标注「该步画面已部分或全部涂黑」 |
| `steps.vtt` | 字幕：每个录到的步骤一条，起点 = 该步 `video_ms` |
| `process.mp4` | 真实屏幕录像（可能不存在，见 `manifest.video.removed_reason`） |
| `keyframes/` | 从打码、涂黑后的录像抽取的帧（不取自涂黑区间）：每步开始 / 结束各一帧（`<8 位补零的 video_ms>-c<用例>-s<步号>-start.jpg` / `-end.jpg`），加场景变化帧（`<8 位补零的 video_ms>-scene.jpg`）；重名时末尾再加 `-2` 等序号 |

## 怎么读

1. 先读 `manifest.json` 与 `trace.jsonl`（或 `process.md`），弄清有哪些用例、哪些步骤录到了（`recorded: true`）。
2. **能看视频的模型**：读 `process.mp4`，配合 `steps.vtt` 或 trace，按每步的 `video_ms` 定位画面。
3. **只能看图的模型**：读 `keyframes/` + `trace.jsonl` / `process.md`。step 行的 `keyframes` 列出挂在该步上的帧，
   `manifest.keyframes.scene` 列出没挂到步骤上的场景变化帧。文件名开头、第一个 `-` 之前的数字（至少 8 位，左补零）
   就是该帧的 `video_ms`，按十进制整数读即可。几步落在同一帧时共用一个文件，所以某步 `keyframes` 里的文件名可能写着相邻那一步的 `-c` / `-s`。
4. 包里既没有视频也没有关键帧时（`manifest.video.file` 为 null 且 `manifest.keyframes.count` 为 0），只能做 ③ ④ 两类文字分析，
   不要输出 `step_check`，并在 `summary` 里说明没有画面可复核。
5. 包里有画面、但你看不到（例如你只能看图而 `keyframes/` 为空）时，`step_check` 照常逐步输出，一律 `uncertain`，并在 `evidence` 说明原因。

读的时候注意：

- `recorded: false` 的事件（API / gRPC / WebSocket / 本机命令 / 移动端 / 桌面端，或落在录制缺口里的步骤）**视频里看不到**，不能用画面复核。
- `occluded: true` 的步骤或 `manifest.occlusions` 里的时段，画面可能被其他窗口盖住或 Chrome 不在前台——这是录制条件问题，不要当成页面缺陷。
- 黑色实心矩形是 codebaby 对 secret 输入做的打码（`masked: true`、`manifest.masks`），不是页面缺陷；不要猜测被遮住的内容。
- **整帧全黑**的时段是 codebaby 按隐私规则做的涂黑（`manifest.blackouts`：不在 Web 用例进行中 `outside_case`、被其他应用遮挡 `occluded`、找不到窗口 `missing`），视频只保留被测页面的画面。
  遇到涂黑段只写「该段画面已按隐私规则涂黑」，**不得推测**其中的内容，也不要当成页面白屏、闪烁等缺陷；
  落在涂黑段里的步骤 `video_ms` 照常给出，`step_check` 对这类步骤写 `uncertain`，并在 `evidence` 里注明「该段画面已按隐私规则涂黑」。
- 文本里的 `****` 是脱敏标记，不是真实取值。
- 时间有误差：`manifest.segments[].alignment.error_ms` 是对齐误差上界，找画面时把窗口前后放宽这么多毫秒。
- `estimated: true` 的 **step** 行时间是估算值，不要据此做帧级定位；case 行的时间总是实测的，它的 `estimated` 只表示该用例的步骤时间是估算的。

## 必须输出的 5 项

1. **逐步复核**（`step_check`）：对每个 `recorded: true` 的 step 恰好输出一条，判断画面能否支撑该步的结论：
   `verdict` 取 `supported`（支撑）/ `unsupported`（矛盾，例如步骤「通过」但画面显示报错或点错了地方）/ `uncertain`（被遮挡、打码、画面不足）。
2. **异常**（`anomaly`）：闪烁、加载慢、遮挡、误点、文案错误，以及其他看得见但步骤结论没反映的问题。
3. **耗时热点**（`hotspot`）：明显偏慢的步骤或用例（看 `duration_ms` 和画面里在等什么）。
4. **用例本身的优化**（`case_improvement`）：冗余步骤、脆弱定位（按序号、坐标、易变文字定位）、缺失断言（做了操作却没检查结果）。
5. **每条结论带视频时间戳**：每条都填 `video_ms`（证据在视频里的起点，毫秒，与 trace 同一时间轴）和它所在的段 `segment`（取自 trace 对应行，或 `manifest.segments` 中包含该时间的段）；
   证据是一段时间时再填 `video_end_ms`。只有结论没有任何画面证据（所涉事件都是 `recorded: false`，例如 API 用例的耗时）时，`video_ms` 与 `segment` 才写 null。
   视频已被删除时（`manifest.video.file` 为 null，`removed_reason` 为 `all_passed` / `mask_failed` / `interrupted` 等），时间戳一律以 trace 为准：涉及 `recorded: true` 的事件照抄 trace 的 `video_ms` / `segment`，不要因为没有视频就写 null；`evidence` 里注明「无画面可核」。

某一类没有发现就不出这一类的条目，不要为了凑数编造结论。

## 输出格式

只输出一个 JSON 对象，遵循 `process-analysis.schema.json`（codebaby 仓库 `docs/schema/process-analysis.schema.json`，
`https://raw.githubusercontent.com/zhizuzhefu/codebaby/main/docs/schema/process-analysis.schema.json`）。拿不到 schema 也没关系，下面的字段说明就是完整约束：

- `format`：固定 `"codebaby.process-analysis/1"`
- `package`：`{"run_id": trace 首行的 run_id, "format": manifest.format}`
- `items[]`：每条结论一项
  - `category`：`step_check` | `anomaly` | `hotspot` | `case_improvement`
  - `severity`：`info` | `low` | `medium` | `high`
  - `case`：trace 里的 `case`（整数）
  - `step`：trace 里的 `step`（整数）；结论针对整个用例时为 null；`step_check` 必须是整数
  - `segment`：整数或 null，**必填**；`video_ms` 有值时它必须有值，`video_ms` 为 null 时它也为 null
  - `video_ms`：整数或 null，**必填**；`step_check` 必须是整数
  - `video_end_ms`：整数或 null，可省略；不小于 `video_ms`；`video_ms` 为 null 时只能是 null 或省略
  - `verdict`：`supported` | `unsupported` | `uncertain`，`step_check` 必填
  - `evidence`：必填、非空——在哪个时间点 / 哪张关键帧看到了什么；视频已被删除时注明「无画面可核」
  - `suggestion`：建议的改法，没有为 null
- `summary`：几句话的总体结论（非空）

示例（节选：真实输出里每个录到的步骤都要有一条 `step_check`）：

```json
{
  "format": "codebaby.process-analysis/1",
  "package": { "run_id": "1797300000000-cli-4242", "format": "codebaby.process/1" },
  "items": [
    {
      "category": "step_check", "severity": "info", "case": 0, "step": 2, "segment": 0,
      "video_ms": 4300, "video_end_ms": 4700, "verdict": "supported",
      "evidence": "00:04.300 点击「保存」后 00:04.700 出现绿色横幅「已保存」（keyframes/00004700-c0-s2-end.jpg）",
      "suggestion": null
    },
    {
      "category": "anomaly", "severity": "medium", "case": 0, "step": null, "segment": 0,
      "video_ms": 1200, "video_end_ms": 2900,
      "evidence": "00:01.200–00:02.900 页面一直空白，主内容约 1.7 秒后才出现",
      "suggestion": "排查首屏加载；用例里在 goto 之后等待主内容出现再操作"
    },
    {
      "category": "case_improvement", "severity": "low", "case": 0, "step": 3, "segment": 0,
      "video_ms": 5100,
      "evidence": "该步按「第 3 个按钮」定位，页面上还有两个外观相同的按钮",
      "suggestion": "改按按钮文字或 testId 定位"
    }
  ],
  "summary": "画面支撑全部步骤的结论；首屏加载约 1.7 秒偏慢，1 处定位脆弱。"
}
```

## 规则

- 只评论 trace 里出现的用例和步骤：`case` / `step` 必须对应 trace 中真实存在的行，**不得编造**未出现在 trace 中的步骤。
- 结论只是建议，不改变 codebaby 的判定；不要重新给用例打「通过 / 失败」。
- 证据要具体到时间点或关键帧文件名；看不清就写 `uncertain` 或不下结论，不要猜。
- 不要在输出里还原、推测或复述任何被打码（`****` 或黑框）或整帧涂黑的内容。
