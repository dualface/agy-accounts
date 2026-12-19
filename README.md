<div align="center">

# agy-accounts

一台机器，多个账号，同时运行 Antigravity CLI（`agy`）。

</div>

多个账号的额度各自独立。一个账号用完了，换另一个账号接着干，不必退出登录再重新登录。

`agy-accounts` 让每个账号只保留自己的登录凭据，其余内容全部共享：对话、设置、插件、历史记录、缓存。在 `agy-1` 里开始的对话，可以在 `agy-2` 里用 `-c` 接着继续。

```bash
agy-1                     # 以账号 1 运行 agy
agy-2 -c                  # 以账号 2 运行，参数原样传给 agy
agy-3 -p "summarize"      # 以账号 3 运行一次
agyc                      # 按订阅额度和周重置时间自动选号运行 agy
agy-accounts usage        # 一次看清所有账号的订阅和剩余额度
```

> 💡 每个 `agy-N` 和 `agyc` 都以 `agy --dangerously-skip-permissions` 启动，并自动信任当前目录和所在 git 仓库的根目录，所以不会弹出信任确认。

---

## 为什么需要 agy-accounts？

**常见做法：**

> 额度用完了，退出登录，换一个账号重新登录。回来时再登录一遍。设置、插件、历史记录还可能对不上。

**用 agy-accounts：**

```console
$ agy-accounts usage
ACCOUNT       PLAN  GROUP                  WINDOW  REMAINING  RESETS                   UPDATED
work (agy-1)  20x   Gemini Models          weekly        14%  12-17 09:18 (in 4d22h)   3m ago
                    Gemini Models          5h            73%  12-12 11:18 (in 3m)
                    Claude and GPT models  weekly       100%  12-17 09:15 (in 4d22h)
                    Claude and GPT models  5h           100%
home (agy-2)  5x    Gemini Models          weekly         0%  12-13 09:15 (in 22h0m)   3m ago
                    Gemini Models          5h           100%
...
```

先看哪个账号还有额度，再用对应的 `agy-N` 手动启动，或配置订阅后直接用 `agyc` 自动选号启动。账号之间随时切换，对话和设置始终是同一份。

---

## 核心特性

- **多账号同时运行**：`agy-1`、`agy-2`、`agy-3` 可以同时开着，互不影响。
- **只隔离凭据**：对话、设置、插件、历史记录全部共享，换账号不用重新配置。
- **自动选号启动**：`agyc` 根据目标模型组、订阅阈值、并发预留和周重置时间自动挑选账号启动，同时保留 `agy-N` 手动选择。
- **额度一览**：`agy-accounts usage` 列出每个账号的订阅类型及各模型组、各时间窗口的剩余比例和重置时间。
- **账号别名**：用 `agy-accounts alias` 给账号起名，额度表里一眼认出是哪个账号。
- **随时升级**：更新 `agy-accounts` 后，正在运行的 `agy` 不用重启。
- **用法和 `agy` 一样**：所有参数原样传给 `agy`。

---

## 安装

需要 Linux 5.6 或更新版本、`fusermount3` 和本机安装的 `agy`。安装挂载辅助程序需要 `sudo`、`setfacl` 和 `setcap`，Ubuntu 对应的软件包有 `fuse3`、`acl` 和 `libcap2-bin`。请用日常账号运行安装命令。

### Homebrew（Linux）

```bash
brew install dualface/tap/agy-accounts
agy-accounts install-helper
```

Homebrew 会安装 `agy-accounts`、`libexec/agy-mount` 以及默认链接 `agy-1`、`agy-2`、`agy-3` 和 `agyc`。因为 Homebrew 安装过程不执行 `sudo`，安装后需运行一次 `agy-accounts install-helper` 完成挂载辅助程序的权限配置；通过 `brew upgrade agy-accounts` 升级后，如需同步更新挂载辅助程序，请再次运行 `agy-accounts install-helper`。卸载前可用 `agy-accounts uninstall-helper` 移除本用户的挂载辅助程序。

后台服务跟随 Homebrew 的 `opt/agy-accounts` 链接。`brew upgrade` 切换版本后，后台服务自动切换到新版本，正在运行的 `agy` 不受影响；旧版本目录被清理后，额度查询照常进行。`agy-accounts link` 建立的链接也指向 `opt/agy-accounts`，升级后无需重建。

> 从 0.2.0 升级时，正在运行的后台服务还不会跟随 `opt` 链接，需要手动过渡一次。以下三步分开执行，不要合并成一段：
>
> 1. 升级，但暂时保留旧版本目录：
>
>    ```bash
>    HOMEBREW_NO_INSTALL_CLEANUP=1 brew upgrade agy-accounts
>    ```
>
> 2. 把后台服务正在运行的旧路径替换为指向 `opt` 的链接，触发切换：
>
>    ```bash
>    old=$(readlink -f /proc/$(pgrep -f 'agy-accounts daemon' | head -1)/exe)
>    ln -s "$(brew --prefix)/opt/agy-accounts/bin/agy-accounts" "${old}.new" && mv -T "${old}.new" "$old"
>    ```
>
> 3. 运行 `agy-accounts status`，直到括号里的版本变为新版本，再清理旧版本目录。过早清理会让后台服务找不到新版本，继续运行旧版本：
>
>    ```bash
>    brew cleanup agy-accounts
>    ```

### 从源码安装

从源码构建安装（需 Rust）：

```bash
make install
```

安装时会把独立的挂载辅助程序放到 `/usr/local/libexec/agy-mount-<UID>`，由 root 持有，通过 ACL 仅向安装用户开放执行权限。该文件带有 `CAP_SYS_ADMIN`，这是一项范围很广的系统能力。请只安装可信构建，并确保安装目录支持 ACL 和文件能力。单独运行 `cargo install` 不会完成这一步，需要运行 `agy-accounts install-helper` 或 `make install-helper`。可以用 `agy-accounts uninstall-helper` 或 `make uninstall-helper` 移除本用户的挂载辅助程序，移除后无法启动新的账号会话。

日常启动无需 sudo。辅助程序创建私有挂载命名空间，把账号的 FUSE 视图和配置挂载到默认路径，并保留共享子目录。启动 agy 前会清空进程能力。子进程保留真实 HOME 和用户组，可以自行启动无特权的 `bwrap`。会话启用了 `no_new_privs`，无法通过 sudo、setuid 或文件能力获得新权限。文件能力还会使动态加载器过滤 `LD_PRELOAD` 等环境变量。

`HOME` 必须与系统登记的主目录一致。挂载目录必须属于当前用户，路径中不能有软链接。账号视图用于切换凭据，同一用户仍可访问其他账号的存储目录。

默认安装到 `~/.local/bin`，并建立 `agy-1`、`agy-2`、`agy-3` 和 `agyc` 命令。请确认 `~/.local/bin` 在 `PATH` 里。

需要更多账号时：

```bash
agy-accounts link --count 5     # 建立 agy-1 .. agy-5 与 agyc
```

安装时也可以直接指定数量：`make install ACCOUNTS=5`。

### 确认更新

在源码目录运行以下命令，对比当前检出的提交、已安装的命令和正在运行的后台服务。

```console
$ git log -1 --format='%cs %H' | cut -c1-18
2026-12-19 abc1234
$ agy-accounts --version
agy-accounts 0.2.0 (2026-12-19 abc1234)
$ agy-accounts status
daemon: running (pid 1234, version 0.2.0 (2026-12-19 abc1234), handovers 1)
```

括号里是构建时 Git 提交的日期和提交号前 7 位。同一天有多次更新时，以提交号为准。未提交的修改不体现在版本信息里。构建时无法读取 Git 信息或后台服务仍在运行旧版时，相应命令只显示包版本号。`status --json` 的 `version` 字段仍只包含包版本号。

## 快速上手

1. 用账号 1 启动，第一次运行时按提示登录：

   ```bash
   agy-1
   ```

2. 用账号 2 启动。同样只在第一次运行时需要登录：

   ```bash
   agy-2
   ```

3. 两个终端可以同时运行。查看各账号的剩余额度：

   ```bash
   agy-accounts usage
   ```

4. 某个账号额度用完了，换一个账号接着上一次的对话：

   ```bash
   agy-3 -c
   ```

---

## 额度用量

`agy-accounts usage` 按账号列出每个模型组、每个时间窗口的剩余比例、重置时间和更新时间。

- 数据由后台自动定期查询，`usage` 只读取已有记录，所以很快。
- 只统计已经登录过的账号。
- 某个账号最近一次查询失败时，表格下方会写明原因，同时保留上一次成功的数据。
- 加 `--json` 输出 JSON，方便脚本使用。

## 账号别名

账号多了以后，`agy-1`、`agy-2` 不容易对上号。给账号起个别名，`usage` 和 `status` 里就显示为 `名称 (agy-N)`：

```bash
agy-accounts alias 1 work     # 设置别名
agy-accounts alias 1          # 查看账号 1 的别名
agy-accounts alias 1 --clear  # 清除别名
agy-accounts alias            # 列出全部别名，加 --json 输出 JSON
```

- 别名最长 32 个字符，不能为空，不能含控制字符，账号之间不能重复。
- 别名只用于显示，启动账号仍然用 `agy-N`。
- 别名保存在 `~/.agy-accounts/<N>/alias`，设置后立即生效。
- `usage --json` 的每个账号包含 `alias` 和 `plan` 字段，未设置时均为 `null`。

## 自动选择账号（agyc）

给已登录账号配置订阅类型后，可以直接用 `agyc` 启动 `agy`，无需手动挑选 `agy-N`：

```bash
agy-accounts plan 1 20x                  # 为账号 1 设置订阅类型
agy-accounts plan 2 5x                   # 为账号 2 设置订阅类型
agy-accounts plan 1                      # 查看账号 1 的订阅
agy-accounts plan 1 --clear              # 清除账号 1 的订阅
agy-accounts plan [--json]               # 列出全部已配置订阅

agy-accounts select                      # 按默认模型预览选择结果和理由（不启动、不预留）
agy-accounts select --model claude-sonnet-5-5-high --json

agyc                                     # 交互启动（stderr 显示一行所选账号与额度）
agyc -c                                  # 原样传递参数给 agy
agyc -p "summarize" --output-format json # 非交互成功时不向输出流附加内容
```

### 订阅与阈值配置

内置订阅默认值（单位均为百分比）：

| 订阅类型 | `min_weekly` | `task_5h` | 说明 |
| -------- | ------------ | --------- | ---- |
| `20x` | `0` | `10` | 按单任务通常不超过 5h 额度 10% 估算 |
| `5x` | `0` | `40` | 可配置的估算默认值（未经实测，可按需调整） |

可在 `~/.agy-accounts/config.json` 中覆盖内置阈值或新增订阅类型（`min_weekly` 取值 `0..=100`，`task_5h` 取值 `(0, 100]`）：

```json
{
  "plans": {
    "20x": { "min_weekly": 5, "task_5h": 10 },
    "5x": { "min_weekly": 0, "task_5h": 35 },
    "custom": { "min_weekly": 10, "task_5h": 20 }
  }
}
```

- 账号订阅保存在 `~/.agy-accounts/<N>/plan`，不自动推断真实套餐；未配置有效订阅的账号不会参与 `agyc` 分配。
- `agy-N` 与 `agy-accounts run <N>` 手动入口不受订阅配置与额度阈值限制。

### 选择规则与预留说明

- **模型识别顺序**：依次读取 `--model`、`--settings`（内联 JSON 或文件路径）、共享 `~/.gemini/antigravity-cli/settings.json` 中的 `model`；支持模型 ID 与显示名称。Gemini（含 Orchestrator）匹配 `gemini-weekly` / `gemini-5h`，Claude 与 GPT 匹配 `3p-weekly` / `3p-5h`；无法识别时直接报错。
- **过滤与刷新**：跳过未登录、未配置有效订阅、目标组窗口不完整或最近一次查询失败的账号。20 分钟内且未跨重置点的有效缓存直接使用；缺失、过期或已跨重置点时由后台轮询按需刷新后再判定。
- **阈值与排序**：按原始比例判断 `weekly > 0` 且 `weekly >= min_weekly`，且 `5h` 扣除同账号同模型组预留后 `>= task_5h`。合格账号依次按 `weekly` 重置最早、`5h` 重置最早、运行实例最少、账号编号最小决胜；缺失重置时间的窗口在对应比较项排在有时间之后。
- **并发预留与限制**：预留是两轮额度查询之间的并发防撞估算，由后台服务按账号和模型组原子登记，并在热交接时保留。启动前失败会释放对应预留；正常退出后保留至下一次成功刷新（且仅清除查询开始前已登记、并被本次查询覆盖的模型组预留）；刷新失败保留预留。无可用账号时非零退出并说明原因与预计恢复时间（可推算时），不会等待额度恢复、降低阈值或在会话中途切换账号。

## 常用命令

| 命令                                                 | 说明                                                         |
| ---------------------------------------------------- | ------------------------------------------------------------ |
| `agy-N [agy 参数]`                                   | 以账号 N 手动运行 agy                                        |
| `agyc [agy 参数]`                                    | 按订阅额度和重置时间自动选择账号运行 agy                     |
| `agy-accounts run <N> [-- agy 参数]`                 | 手动以账号 N 运行 agy，不用软链接时使用                      |
| `agy-accounts plan [N] [套餐] [--clear] [--json]`    | 设置、查看、清除或列出账号订阅类型                           |
| `agy-accounts select [--model 模型] [--json]`        | 预览 `agyc` 的选号结果与排除依据（不启动、不占预留）         |
| `agy-accounts usage [--json]`                        | 查看所有账号的订阅类型与剩余额度                             |
| `agy-accounts alias [N] [名称] [--clear] [--json]`   | 设置、查看或清除账号别名；不带参数时列出全部别名             |
| `agy-accounts status [--json]`                       | 查看后台服务、已启用的账号和正在运行的实例                   |
| `agy-accounts stop [--force] [--json]`               | 停止后台服务；有 agy 在运行时需要加 `--force`                |
| `agy-accounts link [--count N] [--dir DIR] [--json]` | 建立 `agy-1..agy-N` 和 `agyc` 命令，默认 3 个，默认 `~/.local/bin` |
| `agy-accounts install-helper [--helper PATH] [--json]` | 安装或更新本用户的挂载辅助程序 `/usr/local/libexec/agy-mount-<UID>` |
| `agy-accounts uninstall-helper [--json]`             | 移除本用户的挂载辅助程序 `/usr/local/libexec/agy-mount-<UID>` |

后台服务会在运行 `agy-N` 或 `agy-accounts usage` 时自动启动，通常不需要手动管理。`agy` 不在 `PATH` 里时，用环境变量 `AGY_BIN` 指定它的路径。

---

## 注意事项

- 在 `agy-N` 里面不能再运行 `agy-M`。
- 直接运行 `agy` 用的是本机原来的账号，也和各 `agy-N` 共享设置和对话。
- 别的账号刚创建的对话，可能过一会儿才出现在对话列表或搜索里。
- 两个账号同时修改同一项设置时，后保存的生效。
- 后台服务的日志在 `~/.agy-accounts/daemon.log`。

## 开发

```bash
cargo test
cargo clippy --all-targets

# 已安装辅助程序、守护进程运行中、有两个现存账号且已安装 bwrap 时，验证并发挂载、嵌套沙箱与信号处理
make build
agy-1 --help
tests/mount.py 1 2
```

## 许可证

[MIT](LICENSE)
