# tm

`tm` 是一个用 Rust 编写的极简终端会话管理器：后台守护进程持有持久 PTY 会话，客户端只占用终端底部一行显示会话标签，其余终端内容按原始字节透传。

## 功能

- 每个终端窗口独立实例：通过 Alacritty 窗口 ID 隔离守护进程、socket 与会话列表
- 持久终端会话：分离或关闭终端后，会话仍在后台运行（同一终端窗口重新进入可恢复）
- 默认纯净模式：启动时隐藏底边栏，终端内容占满整个窗口
- 极简单行底边栏：需要时用 `Ctrl+T z` 切换显示，或使用 `tm --bar` 启动；只显示会话标签，当前会话高亮，紧贴终端最底部
- 会话切换、新建、重命名、关闭、分离
- 不接管鼠标，不拦截普通按键、Alt 输入法和终端应用的原始输出
- 保留原始 ANSI 序列，支持真彩色、Unicode/宽字符、Kitty 图片协议透传
- 每个会话保留最近 4 MiB 原始输出历史，重新附加或切换会话时重放屏幕
- 自动适应窗口大小变化
- 内置会话保护：关闭当前会话后自动切到其他会话；最后一个会话退出时客户端正常退出
- 可选与魔改版 Alacritty + zsh 钩子配合，把 Alacritty Vi 模式下的编辑同步回 shell 输入缓冲区

## 架构

- `src/main.rs`：命令行入口、Unix socket 协议、公共常量与工具
- `src/daemon.rs`：守护进程、PTY 会话、滚动历史、客户端广播
- `src/client.rs`：终端客户端、原始模式输入解析、底边栏、快捷键、状态链接
- `src/term.rs`：SGR 状态跟踪、输出过滤、宽度计算、底边栏渲染
- `src/vterm.rs`：`libvterm` FFI 封装（跟踪光标位置与尺寸）

每个终端窗口拥有独立的守护进程、socket、锁文件和日志；关闭窗口时会结束该实例的会话并清理 socket。实例 ID 优先取 `TM_INSTANCE`，否则取 Alacritty 的 `ALACRITTY_WINDOW_ID`。

- Unix socket：`$XDG_RUNTIME_DIR/tm-<实例ID>.sock`（无实例 ID 时为 `tm.sock`）
- 缓存与日志：`~/.cache/tm/daemon-<实例ID>.log`、`daemon-<实例ID>.lock`
- shell 缓冲区状态文件：`$TM_STATE_DIR` 或 `$XDG_RUNTIME_DIR` 下的 `tm-shell-<实例ID>-<会话ID>.state`

## 依赖

运行时：

- Linux
- `libc`
- `libvterm.so.0`

编译时：

- Rust 工具链（stable）
- `libvterm` 开发包
- Cargo 依赖：`libc`、`unicode-width`

Arch Linux 示例：

```bash
sudo pacman -S rust libvterm
```

## 编译与安装

```bash
cargo build --release
```

生成二进制：`target/release/tm`

安装到用户目录：

```bash
install -Dm755 target/release/tm ~/.local/bin/tm
```

也可以使用：

```bash
cargo install --path .
```

## 使用

```bash
tm                 # 打开终端会话管理器（默认纯净模式）
tm new             # 新建并进入一个新会话（默认纯净模式）
tm --bar           # 打开并显示底边栏
tm --pure          # 以纯净模式打开（隐藏底边栏）
tm ls              # 列出会话
tm kill <名称>     # 删除会话
tm --help          # 查看帮助
```

也可以直接在 Alacritty 中启动：

```bash
alacritty -e tm
```

## 快捷键

快捷键延续 Zellij 的两段式风格。先按前缀键进入操作模式，再按对应字母或方向键。

### `Ctrl+T` 会话/标签模式

| 按键 | 功能 |
|---|---|
| `n` | 新建会话（自动使用下一个数字编号） |
| `x` | 关闭当前会话 |
| `r` | 重命名当前会话 |
| `h` / `Left` / `Up` / `k` | 上一个会话 |
| `l` / `Right` / `Down` / `j` | 下一个会话 |
| `1`–`9` | 切换到对应编号的会话 |
| `z` | 切换纯净模式（隐藏/显示底边栏） |
| `Esc` / `Ctrl+C` / `Enter` | 退出前缀模式 |

### `Ctrl+O` 会话列表

按下 `Ctrl+O` 弹出会话列表，显示会话名称与当前前台进程说明，支持直接切换：

| 按键 | 功能 |
|---|---|
| `Up` / `Left` / `k` / `Ctrl+P` | 上一个会话 |
| `Down` / `Right` / `j` / `Ctrl+N` | 下一个会话 |
| `Home` / `g` | 跳到第一个会话 |
| `End` / `G` | 跳到最后一个会话 |
| `Enter` | 切换到选中的会话 |
| `Esc` / `Ctrl+C` / `Ctrl+O` | 关闭列表 |
| `d` | 分离（会话保持后台运行） |
| `r` | 关闭列表并重命名当前会话 |

### 重命名输入栏

| 按键 | 功能 |
|---|---|
| `Enter` | 确认重命名 |
| `Esc` / `Ctrl+C` | 取消 |
| `Backspace` | 删除字符 |
| `Ctrl+U` | 清空输入 |

## 环境变量

| 变量 | 说明 |
|---|---|
| `TM_HISTORY_LIMIT` | 每个会话保留的原始输出历史字节数，默认 `4194304`（4 MiB） |
| `TM_SOCKET` | 覆盖默认 Unix socket 路径 |
| `TM_STATE_DIR` | 覆盖 shell 缓冲区状态文件目录 |
| `SHELL` | 新会话使用的 shell，默认 `/bin/zsh` |
| `TM_INSTANCE` | 自定义实例 ID，用于隔离 socket 与会话；优先级高于 `ALACRITTY_WINDOW_ID` |
| `ALACRITTY_WINDOW_ID` | 在 Alacritty 中运行时作为默认实例 ID，并用于维护窗口到当前会话状态文件的链接 |

## 与 Alacritty / zsh 的配合

`tm` 本身可以独立工作。若使用魔改版 Alacritty 和 zsh 状态钩子：

- zsh 将当前输入缓冲区与光标写入状态文件 `tm-shell-<实例ID>-<会话ID>.state`
- `tm` 客户端在窗口状态路径上维护符号链接，指向当前活动会话的状态文件
- 在 Alacritty Vi 模式中编辑并退出时，修改后的输入行会同步回对应 shell 的缓冲区

不使用 Alacritty/zsh 集成时，`tm` 仍可正常提供全部终端会话管理功能。
