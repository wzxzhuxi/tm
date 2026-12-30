# tm

`tm` 是一个用 Rust 编写的极简终端会话管理器。后台守护进程持有持久 PTY 会话，客户端占满整个终端窗口按原始字节透传，通过快捷键管理多个会话。

## 特性

- 每个终端窗口独立实例（按 Alacritty 窗口 ID 隔离），关闭窗口后会话随实例结束
- 会话可新建、切换、重命名、关闭、分离；分离后继续在后台运行
- 纯净全屏：不占额外行，不接管鼠标，不拦截普通按键和终端应用输出
- 保留原始 ANSI 序列（真彩色、Unicode/宽字符、Kitty 图片协议等）
- 每个会话保留最近 4 MiB 输出历史，切换或重连时重放屏幕
- 自动适应窗口大小变化

## 安装

需要 Linux 和 Rust 工具链；Cargo 依赖仅 `libc`、`unicode-width`，无额外系统库。

```bash
cargo build --release
install -Dm755 target/release/tm ~/.local/bin/tm
```

## 使用

```bash
tm                 # 打开会话管理器（没有会话时自动新建）
tm new             # 新建并进入一个会话
tm ls              # 列出会话
tm kill <名称>     # 删除会话
tm --help          # 查看帮助
```

可直接在 Alacritty 中启动：`alacritty -e tm`。

## 快捷键

### Ctrl+T 前缀

| 按键 | 功能 |
|---|---|
| `n` / `x` | 新建 / 关闭当前会话 |
| `r` | 重命名当前会话 |
| `h` `k` / `l` `j` / 方向键 | 上一个 / 下一个会话 |
| `1`–`9` | 切换到对应编号会话 |
| `Esc` / `Ctrl+C` / `Enter` | 退出前缀模式 |

### Ctrl+O 会话列表

弹出会话列表，显示名称、当前路径与前台进程：

| 按键 | 功能 |
|---|---|
| `↑` `←` `k` `Ctrl+P` / `↓` `→` `j` `Ctrl+N` | 上一个 / 下一个 |
| `g` `Home` / `G` `End` | 首个 / 末尾 |
| `Enter` | 切换到选中会话并关闭列表 |
| `r` | 重命名选中会话（`Enter` 确认，`Esc` 取消，`Backspace` 删除，`Ctrl+U` 清空） |
| `d` | 分离（会话保持后台运行） |
| `Esc` / `Ctrl+C` / `Ctrl+O` | 关闭列表 |

## 环境变量

| 变量 | 说明 |
|---|---|
| `TM_HISTORY_LIMIT` | 每会话输出历史字节数，默认 4 MiB |
| `SHELL` | 新会话使用的 shell，默认 `/bin/zsh` |
| `TM_INSTANCE` | 实例 ID，优先于 `ALACRITTY_WINDOW_ID` |
| `ALACRITTY_WINDOW_ID` | 在 Alacritty 中运行时用作实例 ID |
| `TM_SOCKET` / `TM_STATE_DIR` | 覆盖 socket / 状态文件目录 |

## Alacritty / zsh 集成（可选）

配合魔改版 Alacritty 和 zsh 状态钩子，可将 Alacritty Vi 模式下的编辑同步回 shell 输入缓冲区；不使用集成时其余功能不受影响。
