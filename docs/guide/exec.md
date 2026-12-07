# 本机命令 exec

> `codebaby guide exec` · 在本机执行一整行 shell 命令，把退出码、标准输出、标准错误当作「响应」来断言和捕获。典型用法：调接口之后，用 `redis-cli` / `psql` / `ls` 验证缓存、数据库、文件里确实有了副作用

## 先看安全：这会在本机执行命令

**exec 用例会在本机执行你写的那一行命令**，没有开关、没有白名单：

- `{{变量}}` 原样替换进 shell 文本，**引号和转义由你负责**（见下文「引号」）
- 只运行你信任的项目。打开别人的项目、点运行（命令行、桌面端都一样）同样会执行里面的 exec 用例
- 不确定会执行什么，先看：`codebaby run --dry-run -v` 只打印将要执行的命令，一条也不执行
- 密码不要写在命令行里：放进环境变量（`env`，或继承 codebaby 进程已有的环境，如 `REDISCLI_AUTH`），或写成 secret 变量，报告里会自动打码（见「打码」）

## 一个完整的用例

```json case
{
  "name": "缓存已写入",
  "description": "下单后订单缓存应已写入 Redis",
  "exec": {
    "run": "redis-cli -h 127.0.0.1 -p 6379 GET order:{{orderId}}",
    "env": { "REDISCLI_AUTH": "{{redisPass}}" },
    "timeout": "5s"
  },
  "expect": {
    "exitCode": 0,
    "stdout": { "contains": "\"status\":\"paid\"" }
  },
  "capture": { "cached": "exec:stdout" }
}
```

上一个用例（例如创建订单的 HTTP 用例）用 `capture` 取到 `orderId`，这里直接引用。命令的 stdout 如果是 JSON，也可以用 `expect.body` 按路径断言（`{"body": {"status": "paid"}}`），写法同 HTTP 响应体。

新建一个骨架：

```bash
codebaby case new collections/cache 查缓存 --exec "redis-cli GET k"
```

生成 `NN-查缓存.json`，`timeout` 为 `10s`，并带 `"expect": {"exitCode": 0}`。

## 字段

| 字段 | 说明 |
|------|------|
| `run` | 必填。一整行 shell 文本，可含管道、`&&`、重定向；`{{变量}}` 直接替换进去 |
| `cwd` | 工作目录。缺省项目根；相对路径按项目根解析；支持 `{{变量}}`；目录不存在时用例失败、命令不会启动 |
| `env` | 追加或覆盖的环境变量，值支持 `{{变量}}`；其余环境继承 codebaby 进程。变量名只能是字母、数字、下划线，不以数字开头 |
| `timeout` | 人话时长：`"500ms"`、`"5s"`、`"2m"`。缺省 `30s` |

exec 用例不支持 `pre` 脚本；`post` 和 `tests` 可用：`res.text()` 是 stdout 文本，`res.json()` 把 stdout 解析成 JSON（`res.json('a.b')` 按路径安全取值；`data` 是解析好的 stdout，不是 JSON 时为 undefined），`res.status` 是退出码，`res.stderr` 是标准错误文本。一个用例只能有一种协议，不能同时写 `exec` 和 `request`。

## 断言

| expect | exec 里是 |
|--------|-----------|
| `exitCode` | 退出码：`0`、`[0, 3]`（属于其一）、`"{{code}}"`。**不写时隐含 `exitCode = 0`**，所以命令失败的用例默认就是失败 |
| `stdout` | 标准输出文本，比较前去掉末尾的换行。字符串 = 相等；也可写 `{"contains": "…"}`、`{"matches": "…"}`、`{"len": 3}` 等与 `body` 相同的运算符 |
| `stderr` | 标准错误文本，写法同 `stdout` |
| `body` | stdout 解析成 JSON 后按路径断言，与 HTTP 的 `body` 完全相同 |

exec 用例没有状态码和响应头：写 `expect.status` / `expect.headers` / `expectStatus` 会被 `validate` 指出。反过来，`exitCode` / `stdout` / `stderr` 只能写在 exec 用例里。

```json fragment
"expect": { "exitCode": [0, 1], "stdout": "OK", "stderr": { "contains": "warn" } }
```

失败信息和 HTTP 断言同一套：

```text
exitCode = 0           → 实际 3
stdout contains "bye"  → 实际 hello
```

## 捕获

`capture` 的来源：

| 来源 | 取到什么 |
|------|----------|
| `exec:stdout` | 标准输出，去掉末尾换行 |
| `exec:stderr` | 标准错误，去掉末尾换行 |
| `exec:exitCode` | 退出码（数字） |
| 其他路径 | 按 stdout 的 JSON 路径取，同 HTTP 响应体 |

```json fragment
"capture": { "id": "id", "out": "exec:stdout", "code": "exec:exitCode" }
```

exec 用例没有响应头，写 `header:X` 会失败。`exec:` 只能用在 exec 用例上。

## 引号

整行文本交给 shell，变量被替换进去之后再由 shell 解析，所以：

- 值里有空格、`;`、`$`、引号时，要自己加引号：`"run": "echo '{{name}}'"`
- 用单引号包变量时，确保值里没有单引号；值来自不可信的输入（接口响应、外部数据）时，不要直接拼进命令
- 变量没有值（没定义也没捕获到）时，命令不会执行，用例失败并写明缺哪个变量
- `run` 是 `printf '{"n":1}'` 这样带双引号的 JSON 时，写进 JSON 文件要转义成 `\"`

## 超时、输出与进程

- 超时缺省 `30s`。超时后结束**整个进程组**（命令起的后台进程也一起结束），用例失败，错误写「命令在 … 内没有结束」，附 stderr 末尾部分内容；超时的用例不评估断言
- 标准输出和标准错误各保留前 **1 MiB**，超出的部分读掉丢弃（命令不会因为管道写满而卡住），报告里的日志会注明共收到多少字节
- 命令自己退出后，如果还有后台进程持着管道，等约 0.5 秒就结束它们，不会拖住用例
- 被信号结束的命令，退出码记 `128 + 信号号`（shell 的惯例，例如被 `kill -9` 是 137）
- 取消运行时同样结束整个进程组
- stdin 是空的，命令不能等待键盘输入

## 平台

类 Unix（macOS、Linux）用 `/bin/sh -c "<run>"`；Windows 用 `cmd /C "<run>"`，语法按 `cmd` 写。Windows 目前没有自动化测试，只保证能编译，用之前请先 `--dry-run -v` 看清命令。`run --dry-run -v` 打印的「等价命令」形如 `cd '<项目根>' && sh -c '<run>'`，环境变量写在 `sh` 前面。

## 报告与打码

终端、`--report`、`-o` 落盘、history、导出（html / json / text）都会展示命令、工作目录、环境变量、退出码、stdout、stderr 和耗时。会带出敏感值的地方统一打码：

- secret 变量的值，在命令、环境变量、输出里都替换成 `****`
- 命令行里按位置识别密码，即使它不是 secret 变量（命令行原文里的值也会进 stdout / stderr 的打码清单）：
  - `NAME=value` 赋值，NAME 像 `PASSWORD`、`TOKEN`、`SECRET`、`REDISCLI_AUTH` 这类名字
  - 长选项 `--password=…` / `--token …`，以及 `--pass`、`--auth`、`--requirepass`
  - 命令里有 `redis-cli` 时的 `-a <密码>`；有 `mysql` / `mariadb` / `mysqldump` 时紧贴的 `-p<密码>`（`-p 3306` 这种分开写的不动）
  - URL 里的密码：`redis://:密码@host`、`mongodb://用户:密码@host/…`
- 输出里 JSON 的敏感字段名（`password`、`token` 等）的值同样打码
- 短于 8 个字符的密值只在命令行里按位置打码，不会在输出文本里做全文替换（太短会误伤别的内容），所以密码尽量用足够长的值，并放进环境变量而不是命令行

## 常见写法

```bash
# 数据库里有这一行（密码走环境变量 PGPASSWORD）
psql -h db.example.test -U app -tAc "select count(*) from orders where id = {{orderId}}"
# 文件产生了
ls -l /tmp/export-{{date}}.csv
# 接口副作用：日志里有关键字
grep -c "order {{orderId}} paid" /var/log/app/order.log
```

把 `exitCode` 留空就是「命令成功」；`grep -c` 没匹配会退出 1，用 `"exitCode": [0, 1]` 加 `stdout` 一起断言。
