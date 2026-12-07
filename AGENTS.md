# codebaby 项目规则

- **代码与工程规则**：改动前先读 `docs/compound/RULES.md`。
- **隐私与公开仓库约束**：本仓库为公开项目，禁止将真实用户名、内网 IP、私有主机名、SSH 别名、本机绝对路径或任何密钥写入代码、测试、脚本与文档。
- **构建与测试**：优先使用 `Makefile` 入口（`make test`、`make lint`、`make check`）；若环境已安装 `cargo-ramremote`，`Makefile` 与发版脚本会自动复用远端内存盘构建。
- **发版策略（仅本项目）**：
  - **小问题 / bug 修复**：验证通过（测试与 `clippy -D warnings` 全绿）后，直接提交并推送 `origin/main`，自动运行 `scripts/release.sh` 发布补丁小版本（`x.y.z+1`），无需二次询问。
  - **大/次版本（`x.y` 升级）**：涉及 `--bump minor` 或 `--bump major` 时不得自动发布，必须等待维护者人工触发并确认目标版本号。
  - 详细发版流程见 `docs/RELEASING.md`。
