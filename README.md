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
agy-accounts usage        # 一次看清所有账号的剩余额度
```

> 💡 每个 `agy-N` 都以 `agy --dangerously-skip-permissions` 启动，并自动信任当前目录和所在 git 仓库的根目录，所以不会弹出信任确认。

---

## 为什么需要 agy-accounts？

**常见做法：**

> 额度用完了，退出登录，换一个账号重新登录。回来时再登录一遍。设置、插件、历史记录还可能对不上。

**用 agy-accounts：**

```console
$ agy-accounts usage
ACCOUNT       GROUP                  WINDOW  REMAINING  RESETS                   UPDATED
work (agy-1)  Gemini Models          weekly        14%  12-17 09:18 (in 4d22h)   3m ago
              Gemini Models          5h            73%  12-12 11:18 (in 3m)
              Claude and GPT models  weekly       100%  12-17 09:15 (in 4d22h)
              Claude and GPT models  5h           100%
home (agy-2)  Gemini Models          weekly         0%  12-13 09:15 (in 22h0m)   3m ago
              Gemini Models          5h           100%
...
```

先看哪个账号还有额度，再用对应的 `agy-N` 启动。账号之间随时切换，对话和设置始终是同一份。

---

## 核心特性

- **多账号同时运行**：`agy-1`、`agy-2`、`agy-3` 可以同时开着，互不影响。
- **只隔离凭据**：对话、设置、插件、历史记录全部共享，换账号不用重新配置。
- **额度一览**：`agy-accounts usage` 列出每个账号各模型组、各时间窗口的剩余比例和重置时间。
- **账号别名**：用 `agy-accounts alias` 给账号起名，额度表里一眼认出是哪个账号。
- **随时升级**：更新 `agy-accounts` 后，正在运行的 `agy` 不用重启。
- **用法和 `agy` 一样**：所有参数原样传给 `agy`。

---

## 安装

需要 Linux 5.6 或更新版本、Rust、`fusermount3` 和本机安装的 `agy`。安装辅助程序需要 `sudo`、`setfacl` 和 `setcap`，Ubuntu 对应的软件包有 `fuse3`、`acl` 和 `libcap2-bin`。请用日常账号运行安装命令。

```bash
make install
```

安装时会把独立的挂载程序放到 `/usr/local/libexec/agy-mount-<UID>`，由 root 持有，通过 ACL 仅向安装用户开放执行权限。该文件带有 `CAP_SYS_ADMIN`，这是一项范围很广的系统能力。请只安装可信构建，并确保安装目录支持 ACL 和文件能力。单独运行 `cargo install` 不会完成这一步。可以用 `make uninstall-helper` 移除本用户的辅助程序，移除后无法启动新的账号会话。

日常启动无需 sudo。辅助程序创建私有挂载命名空间，把账号的 FUSE 视图和配置挂载到默认路径，并保留共享子目录。启动 agy 前会清空进程能力。子进程保留真实 HOME 和用户组，可以自行启动无特权的 `bwrap`。会话启用了 `no_new_privs`，无法通过 sudo、setuid 或文件能力获得新权限。文件能力还会使动态加载器过滤 `LD_PRELOAD` 等环境变量。

`HOME` 必须与系统登记的主目录一致。挂载目录必须属于当前用户，路径中不能有软链接。账号视图用于切换凭据，同一用户仍可访问其他账号的存储目录。

默认安装到 `~/.local/bin`，并建立 `agy-1`、`agy-2`、`agy-3` 三个命令。请确认 `~/.local/bin` 在 `PATH` 里。

需要更多账号时：

```bash
agy-accounts link --count 5     # 建立 agy-1 .. agy-5
```

安装时也可以直接指定数量：`make install ACCOUNTS=5`。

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
- `usage --json` 的每个账号多一个 `alias` 字段，没设置时为 `null`。

## 常用命令

| 命令                                                 | 说明                                                         |
| ---------------------------------------------------- | ------------------------------------------------------------ |
| `agy-N [agy 参数]`                                   | 以账号 N 运行 agy                                            |
| `agy-accounts run <N> [-- agy 参数]`                 | 同上，不用软链接时使用                                       |
| `agy-accounts usage [--json]`                        | 查看所有账号的剩余额度                                       |
| `agy-accounts alias [N] [名称] [--clear] [--json]`   | 设置、查看或清除账号别名；不带参数时列出全部别名            |
| `agy-accounts status [--json]`                       | 查看后台服务、已启用的账号和正在运行的实例                   |
| `agy-accounts stop [--force] [--json]`               | 停止后台服务；有 agy 在运行时需要加 `--force`                |
| `agy-accounts link [--count N] [--dir DIR] [--json]` | 建立 `agy-1..agy-N` 命令，默认 3 个，默认放在 `~/.local/bin` |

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
