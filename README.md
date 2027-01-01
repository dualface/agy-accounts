<div align="center">

# agy-accounts

一台机器，多个账号，同时运行 Antigravity CLI（`agy`）。

</div>

多个账号的额度各自独立。一个账号用完了，换另一个账号接着干，不必退出登录再重新登录。

`agy-accounts` 为每个账号单独保存登录凭据，并共享对话、设置、插件和历史记录。支持 Linux、macOS（实验性）和 Windows（实验性）。在 `agy-1` 里开始的对话，可以在 `agy-2` 里用 `-c` 接着继续。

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

先看哪个账号还有额度，再用对应的 `agy-N` 手动启动，或直接用 `agyc` 自动选号启动。切换账号时可以继续原来的工作。

---

## 核心特性

- **多账号同时运行**：`agy-1`、`agy-2`、`agy-3` 可以同时开着，互不影响。
- **共享工作内容**：对话和插件目录共享，设置和历史记录由后台合并。
- **自动选号启动**：`agyc` 根据目标模型组、订阅阈值、并发预留和周重置时间自动挑选账号启动，同时保留 `agy-N` 手动选择。
- **额度一览**：`agy-accounts usage` 列出每个账号的订阅类型及各模型组、各时间窗口的剩余比例和重置时间。
- **账号别名**：用 `agy-accounts alias` 给账号起名，额度表里一眼认出是哪个账号。
- **Linux 热升级**：更新 `agy-accounts` 后，正在运行的 `agy` 不用重启。
- **参数透传**：macOS 与 Windows 保留账号目录参数，其余参数原样传给 `agy`。

---

## 安装

### Windows（实验性）

需要 Windows 10/11、本机安装的 [Antigravity CLI](https://antigravity.google/docs/cli/getting-started/)（`agy.exe`）与 Rust 稳定版（或从 GitHub Releases 下载 `agy-accounts-x86_64-pc-windows-msvc.zip`）。无需管理员权限、开发者模式或 FUSE 驱动。

在源码目录（PowerShell）运行以下命令：

```powershell
cargo install --path . --bin agy-accounts --locked
agy-accounts link
# 将 %USERPROFILE%\.local\bin 加入 PATH 后：
agy-1 login
agy-2 login
agy-1 login --status
agy-2 login --status
```

- **登录与隔离**。启动器为每个账号指定 `--gemini_dir %USERPROFILE%\.agy-accounts\<N>\gemini`，设置 `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=true` 与 `AGY_CLI_DISABLE_AUTO_UPDATE=true`，保留 `USERPROFILE`。每次启动前都会以空目录执行 `agy.exe login --status`，未明确报未登录即中止。默认按 `AGY_BIN`、`%LOCALAPPDATA%\agy\bin\agy.exe`、`%USERPROFILE%\.local\bin\agy.exe` 与 `PATH`（`agy.exe`）顺序查找 `agy.exe`。
- **共享与安全边界**。共享目录（`conversations`、`brain`、`cache`、`config` 与 `plugins`/`agents`/`skills`/`workflows` 等）通过无需提权的 NTFS Junction 共享，`AGENTS.md` 与 `GEMINI.md` 通过硬链接共享。私有账号目录与守护进程 Named Pipe 均配置仅允许当前用户 SID 访问的显式保护 DACL；每次启动生成唯一管道名并发布到私有运行目录，客户端连接时核验管道所有者 SID。`settings.json`、`keybindings.json` 与 `history.jsonl` 由后台按三方合并同步回 `%USERPROFILE%\.gemini\antigravity-cli`。
- **命令入口（`link`）**。`agy-accounts link` 默认在 `%USERPROFILE%\.local\bin` 创建 `agy-1.exe..agy-N.exe` 与 `agyc.exe`：同卷使用硬链接，跨卷使用无覆盖独占复制；已存在同名且内容不一致的外部命令或旧版入口时拒绝覆盖。
- **升级与未验证项**。Windows 版不支持无感热交接，且用新版替换原 `agy-accounts.exe` 后，无论是同卷硬链接还是跨卷复制，原有的 `agy-1.exe..agy-N.exe` 与 `agyc.exe` 都会继续指向旧版文件。升级步骤：等所有会话结束并运行 `agy-accounts stop`，替换为新版 `agy-accounts.exe`，移走安装目录中旧的 `agy-1.exe..agy-N.exe` 与 `agyc.exe` 后，用新版主程序按安装时相同的 `--count` 与 `--dir` 参数重新运行 `agy-accounts link`（默认目录与数量可直接执行 `agy-accounts link`），再启动会话（`agy-accounts status` 可核对新版守护进程版本）。交互桌面会话下的 Windows Credential Manager 隔离以及真实双账号并发扣费尚未完成交互实测，首次使用与升级 `agy.exe` 后请先核对两个账号身份与额度。

### macOS（实验性）

先安装 [Antigravity CLI](https://antigravity.google/docs/cli/getting-started/) 和 Rust 稳定版。在源码目录运行以下命令。无需 FUSE、`sudo` 或 `install-helper`。

```bash
make install
export PATH="$HOME/.local/bin:$PATH"
agy-1 login
agy-2 login
agy-1 login --status
agy-2 login --status
```

安装前请先检查目标目录。已有的同名脚本或指向其他程序的链接会阻止创建命令，请自行备份并移走冲突项后重试。指向当前程序的链接会保留。直接指向 Homebrew 版本目录的旧链接需要手工迁移，见下文。

发布包含 macOS 的版本后，Apple Silicon 和 Intel 用户也可以用 `brew install dualface/tap/agy-accounts` 安装。

- **登录与兼容性**。以 agy 1.6.1 为验证基线。启动器为每个账号指定 `--gemini_dir ~/.agy-accounts/<N>/gemini`，设置 `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=true`，保留调用者的 `HOME`。凭据以文件形式保存在当前用户的私有目录中。同一系统用户仍能访问其他账号的文件。请勿分享或同步整个 `~/.agy-accounts` 目录。
- **检查账号**。这些 agy 接口没有公开兼容性保证。每次启动都会用空目录执行 `login --status`，未明确报告未登录就会停止。检查无法证明系统的 `credential-user-scope` 完全隔离。真实双账号并发扣费、退出登录对桌面端的影响和跨账号续聊尚未验证。首次使用及升级 agy 后请核对两个账号身份和额度，发现异常立即停止使用。启动器设置 `AGY_CLI_DISABLE_AUTO_UPDATE=true`，可通过原版 `agy update` 更新。
- **共享范围**。对话、brain 和缓存等目录通过软链接共享。插件、技能、智能体和工作流沿用 agy 的目录布局，新安装使用 `~/.gemini/config`，已有旧目录时兼容 agy 的迁移。原版 agy 迁移后，启动器会更新指向旧目录的账号链接。若新目录已存在且旧目录仍有独立内容，会保留两处数据并报告冲突，请先备份并核对内容。凭据、实例状态、agy Server 目录和未列入共享清单的文件按账号保存。请勿自行传入 `--gemini_dir` 或 `--app_data_dir`。遇到同名目录冲突时启动器会保留原文件并报错。
- **设置同步**。后台定期和退出时将各账号的 `settings.json`、`keybindings.json`、`history.jsonl` 合并到 `~/.gemini/antigravity-cli`。同一账号的实例共用一份本地副本。该账号没有运行实例时，下次启动会先恢复未同步的修改，再读取共享版本。已运行的其他账号不会实时加载新配置。
- **查看后台**。macOS 使用普通用户进程，`agy-accounts status --json` 的 `mounted` 为 `false`，`mountpoint` 指向账号目录。

#### 升级 macOS 后台

从不支持热升级的旧版首次升级时，等所有会话结束后运行一次 `agy-accounts stop`。下次启动命令会自动拉起新版后台，无需重新登录。

此后，在原位置替换源码安装的可执行文件，或通过 Homebrew 升级时，后台会自动检查新版能否接管。交接会等正在进行的额度查询和启动确认结束。交接成功后，`agy-accounts status` 显示的 PID 不变，`handovers` 增加。已启动的 agy 继续运行，后台保留连接和额度预留，继续同步设置和历史。

Homebrew 安装时，后台和 `agy-accounts link` 新建的链接通过 `opt/agy-accounts` 查找程序。若旧链接直接指向某个 `Cellar` 版本，请先用 `ls -l` 核对并移走这些链接，再运行 `agy-accounts link` 重建。该命令不会覆盖已有命令。

若安装路径暂时不可用，后台会继续等待。额度轮询遇到程序路径缺失会重试约 3 秒。超过这个时间仍不可用时，本轮查询会记录失败，自动选号可能暂时跳过该账号，直至下一次查询成功。若新版交接协议不兼容或版本检查失败，旧后台会继续运行。可查看 `~/.agy-accounts/daemon.log` 排查原因。确认新版可用后，等会话结束，运行 `agy-accounts stop` 再启动。

### Linux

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

### 从源码安装（Linux）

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
agy-accounts 0.4.1 (2026-12-19 abc1234)
$ agy-accounts status
daemon: running (pid 1234, version 0.4.1 (2026-12-19 abc1234), handovers 1)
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
- 查询遇到网络瞬断或超时错误（如连接 `EOF`、请求超时）时，守护进程会先在单次 90 秒预算内做最多 2 次快速退避重试（2s → 4s）；若仍失败，会按账号在后台以指数退避（15s → 30s → 60s → 120s，最多 4 次）自动重试，而不必硬等下一轮常规轮询。退避等待期间可被按需 `refresh` 立即唤醒，若同账号的后台查询已在执行，按需请求会直接合并等待该次查询结果。未登录、无资格或本地启动失败等非网络错误不会触发快速重试。
- 用 `agy-accounts refresh` 立即刷新所有已登录账号，或用 `agy-accounts refresh 3` 仅刷新账号 3。文本模式显示当前账号和总数，每个账号完成后立即显示额度或错误，账号之间空一行。使用 `--json` 时，命令在查询结束后输出完整结果。有账号查询失败、超时或没有可刷新账号时返回非零退出码。
- 只列出有登录文件的账号。切换账号后，后台通过登录文件的元数据识别旧缓存。查询期间登录文件变化时，丢弃本次额度并提示重新刷新。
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

登录后，可以直接用 `agyc` 启动 `agy`，无需手动挑选 `agy-N`：

```bash
agy-accounts plan 1 20x                  # 为账号 1 设置订阅类型
agy-accounts plan 2 5x                   # 为账号 2 设置订阅类型
agy-accounts plan 1                      # 查看账号 1 的订阅
agy-accounts plan 1 --clear              # 清除账号 1 的订阅
agy-accounts plan [--json]               # 列出各账号的生效套餐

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
| `1x` | `20` | `100` | 默认套餐，5 小时额度全满时才参与自动选号 |
| `20x` | `5` | `10` | 按单任务通常不超过 5h 额度 10% 估算 |
| `5x` | `10` | `40` | 可配置的估算默认值（未经实测，可按需调整） |

自动选号会跳过周剩余额度低于套餐门槛的账号，恰好达到门槛的账号仍可参与。内置套餐只覆盖 `task_5h` 时保留上表的周额度门槛。自定义套餐未指定 `min_weekly` 时使用 5%。

可在 `~/.agy-accounts/config.json` 中覆盖内置阈值或新增订阅类型（`min_weekly` 取值 `0..=100`，`task_5h` 取值 `(0, 100]`）：

```json
{
  "plans": {
    "20x": { "min_weekly": 8 },
    "5x": { "task_5h": 35 },
    "custom": { "min_weekly": 10, "task_5h": 20 }
  }
}
```

- 账号订阅保存在 `~/.agy-accounts/<N>/plan`，未设置或清除后按 `1x` 处理，无需写入套餐文件。显式设置的未知套餐仍会被排除。
- `agy-N` 与 `agy-accounts run <N>` 手动入口不受订阅配置与额度阈值限制。

### 选择规则与预留说明

- **模型识别顺序**：依次读取 `--model`、`--settings`（内联 JSON 或文件路径）、共享 `~/.gemini/antigravity-cli/settings.json` 中的 `model`；支持模型 ID 与显示名称。Gemini（含 Orchestrator）匹配 `gemini-weekly` / `gemini-5h`，Claude 与 GPT 匹配 `3p-weekly` / `3p-5h`；无法识别时直接报错。
- **过滤与刷新**：跳过未登录、套餐无效、目标组窗口不完整或最近一次查询失败的账号。20 分钟内且未跨重置点的有效缓存直接使用；缺失、过期或已跨重置点时由后台轮询按需刷新后再判定。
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
| `agy-accounts refresh [N] [--json]` | 立即刷新全部已登录账号或指定账号的额度并显示结果 |
| `agy-accounts usage [--json]`                        | 查看所有账号的订阅类型与剩余额度                             |
| `agy-accounts alias [N] [名称] [--clear] [--json]`   | 设置、查看或清除账号别名；不带参数时列出全部别名             |
| `agy-accounts status [--json]`                       | 查看后台服务、已启用的账号和正在运行的实例                   |
| `agy-accounts start [--json]` | 启动后台服务，已运行时复用现有进程 |
| `agy-accounts restart [--force] [--json]` | 重启后台服务，未运行时直接启动。后台服务无响应时结束旧进程再启动新进程。有运行中的实例时默认拒绝，强制重启会中断这些实例的共享状态处理 |
| `agy-accounts stop [--force] [--json]`               | 停止后台服务，无响应时结束其进程；有 agy 在运行时需要加 `--force`                |
| `agy-accounts link [--count N] [--dir DIR] [--json]` | 建立 `agy-1..agy-N` 和 `agyc` 命令（Windows 为 `.exe`），默认 3 个，默认 `~/.local/bin` |
| `agy-accounts install-helper [--helper PATH] [--json]` | 仅 Linux，安装或更新本用户的挂载辅助程序 `/usr/local/libexec/agy-mount-<UID>` |
| `agy-accounts uninstall-helper [--json]`             | 仅 Linux，移除本用户的挂载辅助程序 `/usr/local/libexec/agy-mount-<UID>` |

后台服务会在运行 `agy-N` 或 `agy-accounts usage` 时自动启动，通常不需要手动管理。`agy` 不在 `PATH` 里时，用环境变量 `AGY_BIN` 指定它的路径。

---

## 注意事项

- 在 `agy-N` 里面不能再运行 `agy-M`。
- 直接运行 `agy` 用的是本机原来的账号，也和各 `agy-N` 共享设置和对话。
- 别的账号刚创建的对话，可能过一会儿才出现在对话列表或搜索里。
- 两个账号同时修改同一项设置时，后保存的生效。
- 后台服务的日志在 `~/.agy-accounts/daemon.log`。
- 后台服务异常时（例如 `agy-N` 启动即断开、`agyc` 或 `refresh` 一直没有结果），运行 `agy-accounts restart`。仍有 agy 在运行，或后台服务已无法回答是否有 agy 在运行时，该命令会拒绝并说明原因；确认可以中断后加 `--force`。被中断的 agy 需要退出后重新启动。macOS 上，如果无响应的后台服务来自 0.3.1 或更早版本，需要先手动结束其进程。

## 开发

```bash
cargo test
cargo clippy --all-targets

# Linux 已安装辅助程序、守护进程运行中、有两个现存账号且已安装 bwrap 时，验证并发挂载、嵌套沙箱与信号处理
make build
agy-1 --help
tests/mount.py 1 2
```

### 发版

在 main 上运行以下命令，`X.Y.Z` 为新版本号（不带 `v`）：

```bash
scripts/release.sh X.Y.Z      # 或 make release VERSION=X.Y.Z
```

脚本依次执行：

1. 检查前提：当前分支为 main，工作区干净，与 `origin/main` 一致；标签 `vX.Y.Z` 在本地和远端都不存在；新版本号大于 `Cargo.toml` 当前版本；已安装 `gh` 并登录。任一不满足即退出，不改动任何文件。
2. 更新 `Cargo.toml`、`Cargo.lock` 和上文「确认更新」示例中的版本号。
3. 运行 `cargo test --locked` 与 `cargo clippy --all-targets --locked -- -D warnings`。
4. 提交 `Bump agy-accounts to X.Y.Z`，打附注标签 `vX.Y.Z`，用一次原子推送同时推送 main 和标签。
5. 等待标签触发的 release workflow 完成：构建各平台压缩包，创建 GitHub Release，并同步 `dualface/homebrew-tap`。
6. 确认 tap 中的 formula 已是新版本；如果不是，调用 `scripts/sync-homebrew-tap.sh` 补推后再确认一次。

先用 `scripts/release.sh --dry-run X.Y.Z` 预览：它做同样的前提检查（含 `gh`，加 `--no-wait` 时不查），打印将要产生的改动和后续步骤，不写文件、不提交、不推送。

失败时的处理：

- 推送之前失败（检查不通过、打标签失败、推送被拒）：脚本把本地恢复到运行前的状态。修复原因后，重跑同一条命令。
- 推送之后失败（workflow 失败或超时、tap 未同步）：修复原因（例如在 GitHub 上重跑 workflow）后，运行 `scripts/release.sh --resume X.Y.Z`，只重做等待 workflow 和确认 tap 两步。
- 只想推送、稍后再确认：加 `--no-wait`，之后用 `--resume` 确认。

修改发版脚本后，提交改动并运行 `tests/release_script.sh`。它把当前提交推到一个临时的本地 bare 仓库，用假的 `gh` 和同步脚本替身，在本机验证前提检查、回退、推送和 `--resume` 的各条路径，不访问 GitHub。

## 许可证

[MIT](LICENSE)
