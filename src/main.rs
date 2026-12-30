mod client;
mod daemon;
mod term;
mod vterm;

use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const APP: &str = "tm";
pub const MAX_FRAME: usize = 32 * 1024 * 1024;

pub const C_ATTACH: u32 = 1;
pub const C_SWITCH: u32 = 2;
pub const C_INPUT: u32 = 3;
pub const C_RESIZE: u32 = 4;
pub const C_NEW: u32 = 5;
pub const C_CLOSE: u32 = 6;
pub const C_RENAME: u32 = 7;
pub const C_DETACH: u32 = 8;
pub const C_LIST: u32 = 9;
pub const C_KILL_NAME: u32 = 10;
pub const C_SHUTDOWN: u32 = 11;

pub const S_SESSIONS: u32 = 100;
pub const S_HISTORY: u32 = 101;
pub const S_OUTPUT: u32 = 102;
pub const S_EXIT: u32 = 103;
pub const S_ERROR: u32 = 104;
pub const S_TEXT: u32 = 105;
pub const S_PROCESS: u32 = 106;

pub const HELP: &str = "用法: tm [命令]

  tm              打开极简终端会话管理器（默认纯净模式）
  tm new          新建并进入一个新会话（默认纯净模式）
  tm --bar        打开并显示底边栏
  tm --pure       以纯净模式打开（隐藏底边栏）
  tm ls           列出会话
  tm kill <名称>  删除会话
  tm --help       显示帮助

快捷键（延续 Zellij / zj）：
  Ctrl+T 后：
    n 新建会话    x 关闭会话    r 重命名会话
    h/Left/Up/k 上一个会话    l/Right/Down/j 下一个会话
    1-9 切换会话    z 切换纯净模式（隐藏底边栏）
    Esc 退出前缀

  Ctrl+O：弹出会话列表
    ↑/↓/k/j 选择    Enter 切换    Esc 取消
    d 分离（会话保持后台运行）    r 重命名当前会话

底边栏只占用一行，不接管鼠标；普通按键、Alt 语音输入、
Alacritty 原生搜索和 Kitty 图片协议均保持透传。
";

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: u32,
    pub name: String,
    pub proc: String,
}

pub fn home_dir() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn runtime_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".cache/tm"))
}

pub fn instance_key() -> Option<String> {
    let raw = env::var("TM_INSTANCE")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("ALACRITTY_WINDOW_ID").ok().filter(|s| !s.is_empty()))?;
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    if clean.is_empty() { None } else { Some(clean) }
}

pub fn instance_suffix() -> String {
    instance_key().map(|k| format!("-{k}")).unwrap_or_default()
}

pub fn state_dir() -> PathBuf {
    env::var_os("TM_STATE_DIR")
        .or_else(|| env::var_os("XDG_RUNTIME_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn state_file_name(sid: u32) -> String {
    match instance_key() {
        Some(key) => format!("tm-shell-{key}-{sid}.state"),
        None => format!("tm-shell-{sid}.state"),
    }
}

pub fn sock_path() -> PathBuf {
    if let Some(path) = env::var_os("TM_SOCKET") {
        return PathBuf::from(path);
    }
    runtime_dir().join(format!("tm{}.sock", instance_suffix()))
}

pub fn cache_dir() -> PathBuf {
    home_dir().join(".cache/tm")
}

pub fn log_path() -> PathBuf {
    cache_dir().join(format!("daemon{}.log", instance_suffix()))
}

pub fn lock_path() -> PathBuf {
    cache_dir().join(format!("daemon{}.lock", instance_suffix()))
}

pub fn history_limit() -> usize {
    env::var("TM_HISTORY_LIMIT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v >= 1024)
        .unwrap_or(4 * 1024 * 1024)
}

pub fn proc_stat_ppid_tpgid(pid: i32) -> Option<(i32, i32)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let rest = &stat[close + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let state = *fields.first()?;
    let _ = state;
    let ppid: i32 = fields.get(1)?.parse().ok()?;
    let tpgid: i32 = fields.get(5)?.parse().ok()?;
    Some((ppid, tpgid))
}

pub fn describe_pgid(pgid: i32) -> String {
    if pgid <= 0 {
        return String::new();
    }
    let base = format!("/proc/{pgid}");
    if let Ok(cmdline) = fs::read(format!("{base}/cmdline")) {
        let args: Vec<String> = cmdline
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .collect();
        if let Some(first) = args.first() {
            let mut name = first
                .rsplit('/')
                .next()
                .unwrap_or(first)
                .trim_start_matches('-')
                .to_string();
            if name.is_empty() {
                name = first.clone();
            }
            let mut text = name;
            for arg in args.iter().skip(1) {
                text.push(' ');
                text.push_str(arg);
                if text.chars().count() >= 48 {
                    break;
                }
            }
            let cleaned: String = text.chars().filter(|c| !c.is_control()).collect();
            let cleaned = cleaned.trim();
            if !cleaned.is_empty() {
                let mut out: String = cleaned.chars().take(48).collect();
                if cleaned.chars().count() > 48 {
                    out.push('…');
                }
                return out;
            }
        }
    }
    if let Ok(comm) = fs::read_to_string(format!("{base}/comm")) {
        let c = comm.trim();
        if !c.is_empty() {
            return c.to_owned();
        }
    }
    String::new()
}

pub fn log_daemon(msg: &str) {
    let dir = cache_dir();
    let _ = fs::create_dir_all(&dir);
    let log_path = log_path();
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{secs}] {msg}");
    }
}

pub fn write_all_fd(fd: RawFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
                unsafe { libc::poll(&mut pfd, 1, 100) };
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
        }
        data = &data[n as usize..];
    }
    Ok(())
}

pub fn pack_msg(mtype: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&mtype.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn paint_sessions(sessions: &[(u32, String)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(sessions.len() as u32).to_be_bytes());
    for (sid, name) in sessions {
        let nb = name.as_bytes();
        out.extend_from_slice(&sid.to_be_bytes());
        out.extend_from_slice(&(nb.len() as u32).to_be_bytes());
        out.extend_from_slice(nb);
    }
    out
}

pub fn parse_sessions(payload: &[u8]) -> Vec<SessionInfo> {
    if payload.len() < 4 {
        return Vec::new();
    }
    let count = u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
    let mut pos = 4usize;
    let mut out = Vec::new();
    for _ in 0..count {
        if pos + 8 > payload.len() {
            break;
        }
        let sid = u32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
        let nlen = u32::from_be_bytes(payload[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + nlen > payload.len() {
            break;
        }
        let name = String::from_utf8_lossy(&payload[pos..pos + nlen]).into_owned();
        pos += nlen;
        out.push(SessionInfo { id: sid, name, proc: String::new() });
    }
    out
}

pub fn parse_proc_info(payload: &[u8]) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    if payload.len() < 4 {
        return map;
    }
    let count = u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
    let mut pos = 4usize;
    for _ in 0..count {
        if pos + 8 > payload.len() {
            break;
        }
        let sid = u32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap());
        let plen = u32::from_be_bytes(payload[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + plen > payload.len() {
            break;
        }
        let proc = String::from_utf8_lossy(&payload[pos..pos + plen]).into_owned();
        pos += plen;
        map.insert(sid, proc);
    }
    map
}

pub fn history_payload(sid: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + data.len());
    out.extend_from_slice(&sid.to_be_bytes());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

pub fn parse_history(payload: &[u8]) -> Option<(u32, Vec<u8>)> {
    if payload.len() < 8 {
        return None;
    }
    let sid = u32::from_be_bytes(payload[0..4].try_into().unwrap());
    let dlen = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
    let end = (8 + dlen).min(payload.len());
    Some((sid, payload[8..end].to_vec()))
}

pub fn get_winsize(fd: RawFd) -> (usize, usize) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    if r == 0 && ws.ws_row > 0 && ws.ws_col > 0 {
        (ws.ws_row as usize, ws.ws_col as usize)
    } else {
        (24, 80)
    }
}

pub fn set_winsize(fd: RawFd, rows: usize, cols: usize) {
    let ws = libc::winsize {
        ws_row: rows.max(1) as u16,
        ws_col: cols.max(1) as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ, &ws);
    }
}

pub fn get_term_size() -> (usize, usize) {
    let (mut rows, mut cols) = get_winsize(1);
    if rows < 3 {
        rows = 3;
    }
    if cols < 2 {
        cols = 2;
    }
    (rows, cols)
}

pub fn try_connect() -> Option<UnixStream> {
    UnixStream::connect(sock_path()).ok()
}

pub fn start_daemon() {
    let _ = fs::create_dir_all(cache_dir());
    let log_path = log_path();
    let logf = match OpenOptions::new().create(true).append(true).open(&log_path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let logf2 = match logf.try_clone() {
        Ok(f) => f,
        Err(_) => return,
    };
    let exe = match env::current_exe() {
        Ok(e) => e,
        Err(_) => return,
    };
    let mut cmd = Command::new(exe);
    cmd.arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::from(logf))
        .stderr(Stdio::from(logf2))
        .current_dir(home_dir());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let _ = cmd.spawn();
}

pub fn connect_or_start() -> io::Result<UnixStream> {
    if let Some(s) = try_connect() {
        return Ok(s);
    }
    start_daemon();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(40));
        if let Some(s) = try_connect() {
            return Ok(s);
        }
    }
    Err(io::Error::new(io::ErrorKind::ConnectionRefused, "无法连接到 tm 守护进程"))
}

pub fn recv_frame_blocking(sock: &mut UnixStream) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0u8; 8];
    sock.read_exact(&mut header)?;
    let mtype = u32::from_be_bytes(header[0..4].try_into().unwrap());
    let mlen = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;
    if mlen > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut payload = vec![0u8; mlen];
    if mlen > 0 {
        sock.read_exact(&mut payload)?;
    }
    Ok((mtype, payload))
}

pub fn cli_list() -> i32 {
    let mut sock = match connect_or_start() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tm: {e}");
            return 1;
        }
    };
    let msg = pack_msg(C_LIST, &[]);
    if sock.write_all(&msg).is_err() {
        return 1;
    }
    loop {
        match recv_frame_blocking(&mut sock) {
            Ok((mtype, payload)) => {
                if mtype == S_SESSIONS {
                    for s in parse_sessions(&payload) {
                        println!("{}", s.name);
                    }
                    return 0;
                }
                if mtype == S_ERROR {
                    eprintln!("{}", String::from_utf8_lossy(&payload));
                    return 1;
                }
            },
            Err(_) => return 1,
        }
    }
}

pub fn cli_kill(name: &str) -> i32 {
    if name.is_empty() {
        eprintln!("用法: tm kill <名称>");
        return 2;
    }
    let mut sock = match connect_or_start() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tm: {e}");
            return 1;
        }
    };
    let msg = pack_msg(C_KILL_NAME, name.as_bytes());
    if sock.write_all(&msg).is_err() {
        return 1;
    }
    loop {
        match recv_frame_blocking(&mut sock) {
            Ok((mtype, payload)) if mtype == S_TEXT || mtype == S_ERROR => {
                let mut text = String::from_utf8_lossy(&payload).into_owned();
                if !text.ends_with('\n') {
                    text.push('\n');
                }
                if mtype == S_TEXT {
                    print!("{text}");
                    return 0;
                } else {
                    eprint!("{text}");
                    return 1;
                }
            },
            Ok(_) => continue,
            Err(_) => return 1,
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let code = if args.len() <= 1 {
        client::run_client(true, false)
    } else {
        match args[1].as_str() {
            "--daemon" => daemon::run_daemon(),
            "-h" | "--help" | "help" => {
                print!("{HELP}");
                0
            },
            "ls" => cli_list(),
            "kill" => cli_kill(args[2..].join(" ").trim()),
            "--pure" | "--clean" => client::run_client(true, false),
            "--bar" | "--normal" => client::run_client(false, false),
            "new" | "--new" => {
                let pure = !args[2..].iter().any(|a| a == "--bar" || a == "--normal");
                client::run_client(pure, true)
            },
            "attach" | "a" => client::run_client(true, false),
            other => {
                eprintln!("未知命令: {other}\n");
                eprint!("{HELP}");
                2
            },
        }
    };
    std::process::exit(code);
}

#[allow(dead_code)]
pub fn cwd_bytes() -> Vec<u8> {
    env::current_dir()
        .map(|p| p.as_os_str().as_bytes().to_vec())
        .unwrap_or_else(|_| b"/".to_vec())
}
