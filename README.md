# agy-accounts

让 Antigravity CLI（`agy`）同时以多个账号运行。各账号只隔离登录凭据，其余数据全部共享：对话、brain、设置、插件、历史记录、缓存。

```bash
agy-1                     # 以账号 1 运行 agy
agy-2 -c                  # 以账号 2 运行，参数原样传给 agy
agy-3 -p "summarize"      # 以账号 3 运行一次
agy-accounts status       # 查看守护进程、已挂载账号和运行中的实例
agy-accounts usage        # 查看所有账号的额度用量（--json 输出原始结构）
```

每个 `agy-N` 都会以 `agy --dangerously-skip-permissions` 启动，并把当前目录及其所在 git 仓库的根目录作为本次会话的信任目录传给 agy，所以不会弹出信任确认。

## 安装

依赖：Linux、`bwrap`（bubblewrap）、`fusermount3`（fuse3）、本机已安装的 `agy`。

```bash
make install                 # 安装到 ~/.local/bin，并建立 agy-1..agy-3 软链接
agy-accounts link --count 5  # 需要更多账号时
```

每个账号第一次运行 `agy-N` 时需要登录一次。

## 工作原理

agy 把所有状态写在 `~/.gemini/antigravity-cli` 这一个目录里。OAuth token 也在这个目录的顶层，而且它用"写临时文件、再 rename 覆盖"的方式保存。因此无法只替换单个 token 文件，只能把这一层目录整体按账号区分。

```
agy-N（启动器） ──登记实例──> 守护进程（每个用户一个，按需自动启动）
     │                            │ 为每个有实例在运行的账号挂载 FUSE：
     │                            │   ~/.agy-accounts/N/mnt
     └─ bwrap 私有挂载命名空间
          ~/.gemini/antigravity-cli  ← ~/.agy-accounts/N/mnt（FUSE 视图）
          ~/.gemini/antigravity-cli/<各子目录> ← 真实共享目录（直接挂载）
          ~/.config/antigravity      ← ~/.agy-accounts/N/config-antigravity
          其余路径                    ← 与本机完全相同
```

FUSE 视图里，顶层文件分三类处理：

| 文件 | 去向 |
|---|---|
| `settings.json`、`keybindings.json`、`history.jsonl` | 共享文件。由守护进程读取后返回，写入时合并回 `~/.gemini/antigravity-cli` |
| 子目录 | 真实共享目录。已有子目录由 bwrap 直接挂载，运行中新建的子目录由 FUSE 转发 |
| 其他文件：token、`conversation_summaries.db`（SQLite）、各种缓存、临时文件 | 账号私有，存放在 `~/.agy-accounts/N/store` |

### 共享设置的合并规则

agy 读取共享文件时，守护进程会根据请求的 pid 沿进程树往上查，找到它属于哪个 agy 实例，并记下这个实例读到的版本，作为它的"基准"。

agy 写入时，无论是直接写，还是先写临时文件再 rename：
- 只把相对该实例基准真正变化了的顶层键写进共享文件。
- 期间其他实例或账号所做的修改都会保留。
- 实例手里的旧值不会把别人的修改改回去。
- 写入后，该实例的基准更新为它刚写出的内容。

`history.jsonl` 只追加该实例新增的行。

写入的内容如果不是合法的 JSON 对象，不会合并进共享文件，而是另存为 `~/.agy-accounts/N/store/<文件名>.rejected`，并记入日志。

### 额度用量记录

守护进程轮询所有已登录账号的 `agy usage --json`，账号之间间隔 30 秒，单次最多等待 90 秒。本机有任何 agy 进程在运行时（包括 `agy-N` 和直接运行的 `agy`），每 5 分钟一轮；没有时退避为每 15 分钟一轮。只在上一轮开始满 5 分钟时检查一次是否有 agy 进程；空闲等待期间启动 `agy-N` 会立即唤醒重新判断。轮询以对应账号的身份运行，agy 的日志写到 `~/.agy-accounts/N/usage-poll.log`，不会在共享日志目录里产生新文件。

| 文件 | 内容 |
|---|---|
| `~/.agy-accounts/N/usage.json` | 最近一次结果；查询失败时保留最近一次成功的数据和失败原因 |
| `~/.agy-accounts/N/usage-history.jsonl` | 每次查询一行，保留最近 7 天 |

`agy-accounts usage` 读取这些记录，按账号列出各模型组每个时间窗口的剩余比例、重置时间（本地时区）和更新时间；最近一次查询失败时在表格下方注明原因。守护进程没在运行时，这个命令会顺便启动它。

### 生命周期

- `agy-N` 运行期间，与守护进程的连接一直保持；连接断开（包括崩溃）即视为实例退出。
- 账号的最后一个实例退出 5 秒后，卸载它的 FUSE。
- 卸载时如果 agy 留下的后台进程仍在使用该账号的文件，守护进程不会等它们，而是继续为这些进程服务，直到它们退出。
- 守护进程被强制结束后留下的失效挂载点，会在下次挂载该账号时自动清理。
- 只要有已登录的账号，守护进程就常驻，用于轮询额度；没有已登录账号时，所有实例退出 30 秒后自动退出。
- 守护进程由 `agy-N` 或 `agy-accounts usage` 自动启动；重启机器后，运行其中任一命令即恢复轮询。
- 守护进程完全由事件驱动：实例退出时被唤醒，只在等待上面两个延迟时计时，平时没有定时检查。
- 不依赖 systemd。日志写在 `~/.agy-accounts/daemon.log`。

### 更新时自动交接

守护进程用 inotify 监视自己的可执行文件，平时不做任何检查，不占 CPU。文件被替换后约 1 秒，确认新文件已经写完、不再变化，就把自己交接给新二进制。交接时不卸载任何挂载，正在运行的 agy 不用重启：

1. 先运行新二进制，确认它支持当前的交接状态格式；不兼容或无法执行时放弃交接，旧进程照常服务。
2. 冻结 FUSE 处理：正在处理的请求做完，新请求在动手之前停住。
3. 把状态写入 memfd，保留 `/dev/fuse`、打开的文件、启动器连接和监听 socket 等描述符，原地 exec 新二进制。pid 不变。
4. 新进程恢复状态，接管现有 FUSE 连接，并发送 `FUSE_NOTIFY_RESEND`，让内核把停住的请求重新投递。

交接期间 agy 的文件操作只会停顿十几毫秒。`agy-accounts status` 会显示守护进程的版本和已完成的交接次数。交接依赖 Linux 6.9 及以上内核的 `FUSE_NOTIFY_RESEND`。

## 命令

| 命令 | 说明 |
|---|---|
| `agy-accounts run <N> [-- agy 参数]` | 以账号 N 运行 agy，效果等同 `agy-N` |
| `agy-accounts status [--json]` | 查看守护进程、已挂载账号和实例 |
| `agy-accounts usage [--json]` | 查看所有账号最近记录的额度用量 |
| `agy-accounts stop [--force] [--json]` | 卸载所有账号并停止守护进程；有实例在运行时需要 `--force` |
| `agy-accounts link [--count N] [--dir DIR] [--json]` | 建立 `agy-1..agy-N` 软链接 |

## 限制

- 守护进程的 socket 放在 `$XDG_RUNTIME_DIR/agy-accounts/` 下；没有 `XDG_RUNTIME_DIR` 时放在 `~/.agy-accounts/run/`。两端都只接受同一用户的连接。

- 不支持嵌套：在 `agy-N` 会话内部（环境变量 `AGY_ACCOUNT` 已设置）再运行 `agy-M` 会被拒绝。
- 直接在本机运行 `agy` 时，用的仍是本机原来的账号，相当于第 0 号账号，与各 `agy-N` 共享同一份设置和对话。
- 每个账号有一份独立的 `conversation_summaries.db`（对话摘要缓存）。别的账号刚创建的对话，可能要等这个缓存补齐后才会出现在对话列表或搜索里。
- 共享设置按顶层键合并，同一个键被两个实例同时修改时，后写入的生效。
- 合并依据的是"实例上次读到的版本"。如果 agy 读取了文件，但没有用读到的内容更新它内存里的设置，之后写出的旧值可能覆盖别人的修改。

## 开发

```bash
cargo test
cargo clippy --all-targets
```
