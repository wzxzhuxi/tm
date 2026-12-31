use std::env;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::term::{fit_suffix, str_width, truncate_to_width, OutputParser};
use crate::*;

static SIGNAL_WINCH: AtomicBool = AtomicBool::new(false);
static SIGNAL_STOP: AtomicBool = AtomicBool::new(false);
static SIGNAL_HUP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: libc::c_int) {
    SIGNAL_WINCH.store(true, Ordering::SeqCst);
}

extern "C" fn on_stop(_: libc::c_int) {
    SIGNAL_STOP.store(true, Ordering::SeqCst);
}

extern "C" fn on_hup(_: libc::c_int) {
    SIGNAL_HUP.store(true, Ordering::SeqCst);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TmMode {
    Normal,
    Tab,
}

#[derive(Debug, Clone)]
struct PopupState {
    selected: usize,
    scroll: usize,
    used_alt: bool,
    editing: Option<InputMode>,
}

#[derive(Debug, Clone)]
struct InputMode {
    chars: String,
    original: String,
    pending_utf8: Vec<u8>,
}

struct ReplayState {
    data: Vec<u8>,
    offset: usize,
}

fn is_ctrl_t_token(tok: &[u8]) -> bool {
    tok.starts_with(b"\x1b[116;5") && tok.ends_with(b"u")
}

fn is_ctrl_o_token(tok: &[u8]) -> bool {
    tok.starts_with(b"\x1b[111;5") && tok.ends_with(b"u")
}

fn is_terminal_reply(token: &[u8]) -> bool {
    if token.starts_with(b"\x1b[")
        && token.len() >= 3
        && matches!(*token.last().unwrap(), b'R' | b'n' | b'c' | b'y' | b'u')
    {
        return true;
    }
    token.starts_with(b"\x1b]")
        || token.starts_with(b"\x1b_")
        || token.starts_with(b"\x1bP")
        || token.starts_with(b"\x1b^")
        || token.starts_with(b"\x1bX")
}

/// Returns the full escape token length at `idx`, or Err if incomplete.
fn parse_input_escape(buf: &[u8], idx: usize, flush: bool) -> Result<usize, ()> {
    let n = buf.len();
    if idx + 1 >= n {
        return if flush { Ok(n - idx) } else { Err(()) };
    }
    let b1 = buf[idx + 1];
    match b1 {
        0x5b => {
            let mut k = idx + 2;
            while k < n && !(0x40..=0x7e).contains(&buf[k]) {
                k += 1;
            }
            if k >= n {
                if flush || n - idx > 8192 {
                    Ok(n - idx)
                } else {
                    Err(())
                }
            } else {
                Ok(k + 1 - idx)
            }
        },
        0x4f => {
            if idx + 2 >= n {
                if flush {
                    Ok(n - idx)
                } else {
                    Err(())
                }
            } else {
                Ok(3)
            }
        },
        0x5d => {
            let start = idx + 2;
            let bel = buf[start.min(n)..].iter().position(|&b| b == 0x07).map(|o| start + o);
            let st = buf[start.min(n)..]
                .windows(2)
                .position(|w| w == b"\x1b\\")
                .map(|o| start + o);
            if bel.is_none() && st.is_none() {
                if flush || n - idx > 65536 {
                    return Ok(n - idx);
                }
                return Err(());
            }
            let end = match (bel, st) {
                (Some(b), Some(s)) if b < s => b + 1,
                (Some(b), None) => b + 1,
                (_, Some(s)) => s + 2,
                _ => unreachable!(),
            };
            Ok(end - idx)
        },
        0x50 | 0x5f | 0x5e | 0x58 => {
            let start = idx + 2;
            let st = buf[start.min(n)..]
                .windows(2)
                .position(|w| w == b"\x1b\\")
                .map(|o| start + o);
            match st {
                Some(s) => Ok(s + 2 - idx),
                None => {
                    if flush || n - idx > 4 * 1024 * 1024 {
                        Ok(n - idx)
                    } else {
                        Err(())
                    }
                },
            }
        },
        _ => Ok(2),
    }
}

pub struct Client {
    sock: UnixStream,
    rows: usize,
    cols: usize,
    sessions: Vec<SessionInfo>,
    active_id: Option<u32>,
    parser: OutputParser,
    sock_buf: Vec<u8>,
    inbuf: Vec<u8>,
    tm_mode: TmMode,
    popup: Option<PopupState>,
    popup_resized: bool,
    skip_history_once: bool,
    exit_on_signal: bool,
    shutdown_preserve: bool,
    running: bool,
    replay: Option<ReplayState>,
    cleaned: bool,
    initialized: bool,
    orig_termios: Option<libc::termios>,
    drop_responses_until: Instant,
    esc_deadline: Option<Instant>,
    state_link: Option<PathBuf>,
}

impl Client {
    fn new(sock: UnixStream) -> Self {
        let (rows, cols) = get_term_size();
        Self {
            sock,
            rows,
            cols,
            sessions: Vec::new(),
            active_id: None,
            parser: OutputParser::new(rows.max(1), cols),
            sock_buf: Vec::new(),
            inbuf: Vec::new(),
            tm_mode: TmMode::Normal,
            popup: None,
            popup_resized: false,
            skip_history_once: false,
            exit_on_signal: false,
            shutdown_preserve: false,
            running: true,
            replay: None,
            cleaned: false,
            initialized: false,
            orig_termios: None,
            drop_responses_until: Instant::now(),
            esc_deadline: None,
            state_link: None,
        }
    }

    fn send_resize(&mut self) {
        let mut payload = Vec::with_capacity(8);
        payload.extend_from_slice(&(self.rows as u32).to_be_bytes());
        payload.extend_from_slice(&(self.cols as u32).to_be_bytes());
        self.send_msg(C_RESIZE, &payload);
    }

    fn write_out(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if write_all_fd(1, data).is_err() {
            self.running = false;
        }
    }

    fn send_msg(&mut self, mtype: u32, payload: &[u8]) {
        let data = pack_msg(mtype, payload);
        let mut view: &[u8] = &data;
        while !view.is_empty() {
            match self.sock.write(view) {
                Ok(n) if n > 0 => view = &view[n..],
                Ok(_) => {
                    self.running = false;
                    return;
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let mut pfd = libc::pollfd {
                        fd: self.sock.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let r = unsafe { libc::poll(&mut pfd, 1, 1000) };
                    if r <= 0 {
                        self.running = false;
                        return;
                    }
                },
                Err(_) => {
                    self.running = false;
                    return;
                },
            }
        }
    }

    fn update_shell_state_link(&mut self, sid: u32) {
        let Some(window_id) = env::var_os("ALACRITTY_WINDOW_ID") else { return };
        let runtime = state_dir();
        let link = runtime.join(format!("alacritty-zsh-{}.state", window_id.to_string_lossy()));
        let target = state_file_name(sid);
        let tmp = runtime.join(format!(
            "alacritty-zsh-{}.state.tm-{}.tmp",
            window_id.to_string_lossy(),
            std::process::id()
        ));
        self.state_link = Some(link.clone());
        let _ = fs::remove_file(&tmp);
        if symlink(&target, &tmp).is_ok() {
            let _ = fs::rename(&tmp, &link);
        }
    }

    fn clear_shell_state_link(&mut self) {
        let Some(link) = self.state_link.take() else { return };
        if let Ok(meta) = fs::symlink_metadata(&link) {
            if meta.file_type().is_symlink() {
                if let Ok(target) = fs::read_link(&link) {
                    if target.to_string_lossy().starts_with("tm-shell-") {
                        let _ = fs::remove_file(&link);
                    }
                }
            }
        }
    }

    fn begin_replay(&mut self, sid: u32, data: Vec<u8>) {
        self.write_out(b"\x1bc");
        let rows = self.rows.max(1);
        self.parser = OutputParser::new(rows, self.cols);
        self.inbuf.clear();
        self.esc_deadline = None;
        self.active_id = Some(sid);
        self.update_shell_state_link(sid);
        let region = format!("\x1b[1;{rows}r").into_bytes();
        self.write_out(&region);
        self.replay = Some(ReplayState { data, offset: 0 });
    }

    fn process_replay(&mut self) {
        let Some(mut state) = self.replay.take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_millis(4);
        let mut finished = false;
        loop {
            if state.offset >= state.data.len() {
                finished = true;
                break;
            }
            let end = (state.offset + 65536).min(state.data.len());
            let filtered = self.parser.feed(&state.data[state.offset..end], true);
            if !filtered.is_empty() {
                let bytes: &[u8] = &filtered;
                self.write_out(bytes);
            }
            state.offset = end;
            if !self.running {
                finished = true;
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        if finished {
            if self.running {
                let leftover = self.parser.flush_pending();
                if !leftover.is_empty() {
                    self.write_out(&leftover);
                }
                self.initialized = true;
                self.drop_responses_until = Instant::now() + Duration::from_millis(500);
            }
        } else {
            self.replay = Some(state);
        }
    }

    fn process_output(&mut self, data: &[u8]) {
        let filtered = self.parser.feed(data, false);
        if !filtered.is_empty() {
            let bytes: &[u8] = &filtered;
            self.write_out(bytes);
        }
    }

    fn handle_resize(&mut self) {
        let (new_rows, new_cols) = get_term_size();
        if new_rows == self.rows && new_cols == self.cols {
            return;
        }
        if self.popup.is_some() {
            self.rows = new_rows;
            self.cols = new_cols;
            self.parser.resize(self.rows.max(1), self.cols);
            self.send_resize();
            self.popup_resized = true;
            self.adjust_popup_scroll();
            self.draw_popup();
            return;
        }
        self.rows = new_rows;
        self.cols = new_cols;
        let rows = self.rows.max(1);
        let (cur_r, cur_c) = self.parser.resize(rows, self.cols);
        let region = format!("\x1b[1;{rows}r").into_bytes();
        let cup = format!("\x1b[{};{}H", cur_r + 1, cur_c + 1).into_bytes();
        let mut out = Vec::new();
        out.extend_from_slice(&region);
        out.extend_from_slice(&cup);
        self.write_out(&out);
        self.send_resize();
    }

    fn send_input(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let Some(sid) = self.active_id else { return };
        let mut payload = Vec::with_capacity(4 + data.len());
        payload.extend_from_slice(&sid.to_be_bytes());
        payload.extend_from_slice(data);
        self.send_msg(C_INPUT, &payload);
    }

    fn handle_stdin(&mut self, data: &[u8]) {
        if self.popup.is_some() {
            self.handle_popup_input(data);
        } else {
            self.inbuf.extend_from_slice(data);
            self.process_normal_input(false);
        }
    }

    fn flush_incomplete_input(&mut self) {
        if self.inbuf.is_empty() {
            return;
        }
        let buf = std::mem::take(&mut self.inbuf);
        if self.tm_mode != TmMode::Normal {
            self.tm_mode = TmMode::Normal;
        } else {
            self.send_input(&buf);
        }
    }

    fn process_normal_input(&mut self, flush_incomplete: bool) {
        let buf = std::mem::take(&mut self.inbuf);
        let mut pos = 0usize;
        while pos < buf.len() {
            match self.tm_mode {
                TmMode::Normal => {
                    let mut next_idx = buf.len();
                    let mut kind = 0u8;
                    for (i, &b) in buf[pos..].iter().enumerate() {
                        if b == 0x1b {
                            next_idx = pos + i;
                            kind = 0x1b;
                            break;
                        }
                        if b == 0x14 || b == 0x0f {
                            next_idx = pos + i;
                            kind = b;
                            break;
                        }
                    }
                    if kind == 0 {
                        self.send_input(&buf[pos..]);
                        break;
                    }
                    if next_idx > pos {
                        self.send_input(&buf[pos..next_idx]);
                    }
                    pos = next_idx;
                    if kind == 0x14 {
                        self.tm_mode = TmMode::Tab;
                        pos += 1;
                        self.esc_deadline = None;
                        continue;
                    }
                    if kind == 0x0f {
                        pos += 1;
                        self.open_popup(false);
                        if self.popup.is_some() {
                            let rest = buf[pos..].to_vec();
                            if !rest.is_empty() {
                                self.handle_popup_input(&rest);
                            }
                            self.esc_deadline = None;
                            return;
                        }
                        self.esc_deadline = None;
                        continue;
                    }
                    // Escape sequence in normal mode.
                    match parse_input_escape(&buf, pos, flush_incomplete) {
                        Err(()) => {
                            self.inbuf = buf[pos..].to_vec();
                            self.esc_deadline = Some(Instant::now() + Duration::from_millis(50));
                            return;
                        },
                        Ok(len) => {
                            let end = pos + len;
                            if end > buf.len() {
                                self.inbuf = buf[pos..].to_vec();
                                self.esc_deadline =
                                    Some(Instant::now() + Duration::from_millis(50));
                                return;
                            }
                            let tok = buf[pos..end].to_vec();
                            let mut opened_popup = false;
                            if is_ctrl_t_token(&tok) {
                                self.tm_mode = TmMode::Tab;
                            } else if is_ctrl_o_token(&tok) {
                                self.open_popup(false);
                                opened_popup = true;
                            } else if !(Instant::now() < self.drop_responses_until
                                && is_terminal_reply(&tok))
                            {
                                self.send_input(&tok);
                            }
                            pos = end;
                            if opened_popup && self.popup.is_some() {
                                let rest = buf[pos..].to_vec();
                                if !rest.is_empty() {
                                    self.handle_popup_input(&rest);
                                }
                                self.esc_deadline = None;
                                return;
                            }
                        },
                    }
                },
                TmMode::Tab => {
                    let b = buf[pos];
                    if b == 0x1b && pos + 1 >= buf.len() {
                        self.tm_mode = TmMode::Normal;
                        pos += 1;
                        continue;
                    }
                    if b == 0x1b {
                        match parse_input_escape(&buf, pos, flush_incomplete) {
                            Err(()) => {
                                self.inbuf = buf[pos..].to_vec();
                                self.esc_deadline =
                                    Some(Instant::now() + Duration::from_millis(50));
                                return;
                            },
                            Ok(len) => {
                                let end = pos + len;
                                if end > buf.len() {
                                    self.inbuf = buf[pos..].to_vec();
                                    self.esc_deadline =
                                        Some(Instant::now() + Duration::from_millis(50));
                                    return;
                                }
                                let tok = buf[pos..end].to_vec();
                                self.handle_tm_mode_token(&tok);
                                pos = end;
                            },
                        }
                    } else {
                        pos += 1;
                        self.handle_tm_mode_byte(b);
                    }
                    if self.popup.is_some() {
                        let rest = buf[pos..].to_vec();
                        if !rest.is_empty() {
                            self.handle_popup_input(&rest);
                        }
                        self.esc_deadline = None;
                        return;
                    }
                    if !self.running {
                        return;
                    }
                },
            }
        }
        self.esc_deadline = None;
    }

    fn handle_tm_mode_token(&mut self, tok: &[u8]) {
        if tok == b"\x1b" {
            self.tm_mode = TmMode::Normal;
            return;
        }
        match tok {
            b"\x1b[D" | b"\x1bOD" => {
                self.tm_mode = TmMode::Normal;
                self.switch_relative(-1);
            },
            b"\x1b[C" | b"\x1bOC" => {
                self.tm_mode = TmMode::Normal;
                self.switch_relative(1);
            },
            b"\x1b[A" | b"\x1bOA" => {
                self.tm_mode = TmMode::Normal;
                self.switch_relative(-1);
            },
            b"\x1b[B" | b"\x1bOB" => {
                self.tm_mode = TmMode::Normal;
                self.switch_relative(1);
            },
            _ => {},
        }
    }

    fn handle_tm_mode_byte(&mut self, b: u8) {
        if b == 0x14 {
            self.tm_mode = TmMode::Tab;
            return;
        }
        if b == 0x0f {
            self.tm_mode = TmMode::Normal;
            self.open_popup(false);
            return;
        }
        if matches!(b, 0x03 | 0x0d | 0x0a) {
            self.tm_mode = TmMode::Normal;
            return;
        }
        match self.tm_mode {
            TmMode::Tab => match b {
                b'h' | b'k' => {
                    self.tm_mode = TmMode::Normal;
                    self.switch_relative(-1);
                },
                b'l' | b'j' => {
                    self.tm_mode = TmMode::Normal;
                    self.switch_relative(1);
                },
                b'n' => {
                    self.tm_mode = TmMode::Normal;
                    let mut payload = Vec::with_capacity(2 + 64);
                    payload.extend_from_slice(&0u16.to_be_bytes());
                    payload.extend_from_slice(&cwd_bytes());
                    self.send_msg(C_NEW, &payload);
                },
                b'x' => {
                    self.tm_mode = TmMode::Normal;
                    if let Some(sid) = self.active_id {
                        self.send_msg(C_CLOSE, &sid.to_be_bytes());
                    }
                },
                b'r' => {
                    self.tm_mode = TmMode::Normal;
                    self.open_popup(true);
                },
                b'1'..=b'9' => {
                    self.tm_mode = TmMode::Normal;
                    self.switch_index((b - b'1') as usize);
                },
                _ => {},
            },
            TmMode::Normal => {},
        }
    }

    fn switch_index(&mut self, index: usize) {
        let Some(sess) = self.sessions.get(index) else { return };
        let sid = sess.id;
        if Some(sid) == self.active_id {
            return;
        }
        self.send_msg(C_SWITCH, &sid.to_be_bytes());
    }

    fn switch_relative(&mut self, delta: isize) {
        if self.sessions.is_empty() {
            return;
        }
        let ids: Vec<u32> = self.sessions.iter().map(|s| s.id).collect();
        let idx = ids.iter().position(|id| Some(*id) == self.active_id).unwrap_or(0) as isize;
        let len = ids.len() as isize;
        let next = ((idx + delta) % len + len) % len;
        let sid = ids[next as usize];
        if Some(sid) == self.active_id {
            return;
        }
        self.send_msg(C_SWITCH, &sid.to_be_bytes());
    }

    fn popup_visible_rows(&self) -> usize {
        let n = self.sessions.len();
        if n == 0 {
            return 0;
        }
        n.min(self.rows.saturating_sub(6).max(1))
    }

    fn adjust_popup_scroll(&mut self) {
        let n = self.sessions.len();
        let visible = self.popup_visible_rows();
        if let Some(popup) = self.popup.as_mut() {
            if n == 0 {
                popup.selected = 0;
                popup.scroll = 0;
                return;
            }
            if popup.selected >= n {
                popup.selected = n - 1;
            }
            if visible == 0 {
                popup.scroll = 0;
                return;
            }
            if popup.selected < popup.scroll {
                popup.scroll = popup.selected;
            } else if popup.selected >= popup.scroll + visible {
                popup.scroll = popup.selected + 1 - visible;
            }
            let max_scroll = n.saturating_sub(visible);
            if popup.scroll > max_scroll {
                popup.scroll = max_scroll;
            }
        }
    }

    fn open_popup(&mut self, edit: bool) {
        if let Some(updated) = refresh_session_info() {
            if !updated.is_empty() {
                self.sessions = updated;
            }
        }
        if self.sessions.is_empty() {
            return;
        }
        let selected = self
            .sessions
            .iter()
            .position(|s| Some(s.id) == self.active_id)
            .unwrap_or(0);
        let used_alt = !self.parser.alt_screen;
        let editing = if edit {
            Some(InputMode {
                chars: String::new(),
                original: self.sessions[selected].name.clone(),
                pending_utf8: Vec::new(),
            })
        } else {
            None
        };
        self.popup = Some(PopupState { selected, scroll: 0, used_alt, editing });
        self.inbuf.clear();
        self.esc_deadline = None;
        self.adjust_popup_scroll();
        if used_alt {
            self.write_out(b"\x1b[?1049h\x1b[?25l");
        } else {
            self.write_out(b"\x1b[?25l");
        }
        self.draw_popup();
    }

    fn draw_popup(&mut self) {
        if self.popup.is_none() {
            return;
        }
        let n = self.sessions.len();
        let mut out = Vec::new();
        out.extend_from_slice(b"\x1b[0m\x1b[2J\x1b[H");
        if n == 0 {
            self.write_out(&out);
            return;
        }
        let visible = self.popup_visible_rows();
        let (selected, scroll) = {
            let popup = self.popup.as_ref().unwrap();
            (popup.selected, popup.scroll)
        };
        let visible_sessions = &self.sessions[scroll.min(n)..(scroll + visible).min(n)];
        let max_name = visible_sessions.iter().map(|s| str_width(&s.name)).max().unwrap_or(0);
        let max_proc = visible_sessions.iter().map(|s| str_width(&s.proc)).max().unwrap_or(0);
        let max_path = visible_sessions
            .iter()
            .map(|s| str_width(&display_path(&s.path)))
            .max()
            .unwrap_or(0);
        let has_proc = max_proc > 0;
        let has_path = max_path > 0;
        let max_total = self.cols.max(2);
        let desired = 1
            + max_name
            + if has_path { 2 + max_path } else { 0 }
            + if has_proc { 2 + max_proc } else { 0 };
        let w = desired.min(max_total).max(2);
        let name_col = max_name.min(w.saturating_sub(1));
        let mut remaining = w.saturating_sub(1 + name_col);
        let path_avail = if has_path && remaining >= 3 {
            let take = max_path.min(remaining - 2);
            remaining -= 2 + take;
            take
        } else {
            0
        };
        let proc_avail =
            if has_proc && remaining >= 3 { max_proc.min(remaining - 2) } else { 0 };
        let x0 = self.cols.saturating_sub(w) / 2 + 1;
        let y0 = self.rows.saturating_sub(visible) / 2 + 1;
        let name_style: &[u8] = b"\x1b[0;38;2;216;222;233m";
        let path_style: &[u8] = b"\x1b[0;38;2;163;190;140m";
        let proc_style: &[u8] = b"\x1b[0;38;2;129;161;193m";
        let selected_style: &[u8] = b"\x1b[1;38;2;46;52;64;48;2;136;192;208m";

        for i in 0..visible {
            let Some(sess) = self.sessions.get(scroll + i) else { break };
            let name = truncate_to_width(&sess.name, name_col);
            let mut name_part = format!(" {name}");
            let npw = str_width(&name_part);
            if npw < 1 + name_col {
                name_part.push_str(&" ".repeat(1 + name_col - npw));
            }
            let mut path_part = String::new();
            if path_avail > 0 {
                let path_text = truncate_left_to_width(&display_path(&sess.path), path_avail);
                path_part.push_str("  ");
                path_part.push_str(&path_text);
                let pw = 2 + str_width(&path_text);
                if pw < 2 + path_avail {
                    path_part.push_str(&" ".repeat(2 + path_avail - pw));
                }
            }
            let mut proc_part = String::new();
            if proc_avail > 0 {
                let proc_text = truncate_to_width(&sess.proc, proc_avail);
                proc_part.push_str("  ");
                proc_part.push_str(&proc_text);
                let ppw = 2 + str_width(&proc_text);
                if ppw < 2 + proc_avail {
                    proc_part.push_str(&" ".repeat(2 + proc_avail - ppw));
                }
            }
            let mut row = name_part.clone();
            row.push_str(&path_part);
            row.push_str(&proc_part);
            let rw = str_width(&row);
            if rw < w {
                row.push_str(&" ".repeat(w - rw));
            }
            out.extend_from_slice(format!("\x1b[{};{}H", y0 + i, x0).as_bytes());
            if scroll + i == selected {
                out.extend_from_slice(selected_style);
                out.extend_from_slice(row.as_bytes());
            } else {
                out.extend_from_slice(name_style);
                out.extend_from_slice(name_part.as_bytes());
                if !path_part.is_empty() {
                    out.extend_from_slice(path_style);
                    out.extend_from_slice(path_part.as_bytes());
                }
                out.extend_from_slice(proc_style);
                out.extend_from_slice(proc_part.as_bytes());
                let used = str_width(&name_part)
                    + str_width(&path_part)
                    + str_width(&proc_part);
                if used < w {
                    out.extend_from_slice(b" ".repeat(w - used).as_slice());
                }
            }
            out.extend_from_slice(b"\x1b[0m");
        }
        if let Some(edit) = self.popup.as_ref().and_then(|p| p.editing.as_ref()) {
            let y = (y0 + visible).min(self.rows.max(1));
            let prompt = format!(" 重命名 {}: {}", edit.original, edit.chars);
            let avail = self.cols.saturating_sub(1).max(1);
            let shown = fit_suffix(&prompt, avail);
            let pw = str_width(&shown);
            let px = self.cols.saturating_sub(pw + 1) / 2;
            out.extend_from_slice(format!("\x1b[{y};{}H", px + 1).as_bytes());
            out.extend_from_slice(selected_style);
            out.extend_from_slice(shown.as_bytes());
            out.extend_from_slice(b"\x1b[7m \x1b[27m");
            out.extend_from_slice(b"\x1b[0m");
        }
        out.extend_from_slice(b"\x1b[0m");
        self.write_out(&out);
    }

    fn move_popup_selection(&mut self, delta: isize) {
        let n = self.sessions.len();
        if n == 0 || self.popup.is_none() {
            return;
        }
        if let Some(popup) = self.popup.as_mut() {
            let len = n as isize;
            popup.selected = (((popup.selected as isize + delta) % len + len) % len) as usize;
        }
        self.adjust_popup_scroll();
        self.draw_popup();
    }

    fn set_popup_selection(&mut self, index: usize) {
        if self.sessions.is_empty() || self.popup.is_none() {
            return;
        }
        let n = self.sessions.len();
        if let Some(popup) = self.popup.as_mut() {
            popup.selected = index.min(n - 1);
        }
        self.adjust_popup_scroll();
        self.draw_popup();
    }

    fn close_popup(&mut self, switch_to: Option<u32>) {
        let Some(popup) = self.popup.take() else { return };
        self.inbuf.clear();
        self.esc_deadline = None;
        let mut out = Vec::new();
        if popup.used_alt {
            out.extend_from_slice(b"\x1b[?1049l\x1b[?25h");
            if self.popup_resized {
                self.popup_resized = false;
                let rows = self.rows.max(1);
                let (cr, cc) = self.parser.cursor();
                let cr = cr.min(rows.saturating_sub(1));
                let cc = cc.min(self.cols.saturating_sub(1));
                let region = format!("\x1b[1;{rows}r").into_bytes();
                let cup = format!("\x1b[{};{}H", cr + 1, cc + 1).into_bytes();
                out.extend_from_slice(&region);
                out.extend_from_slice(&cup);
            }
        } else {
            out.extend_from_slice(b"\x1b[?25h");
            self.popup_resized = false;
        }
        self.write_out(&out);
        if let Some(sid) = switch_to {
            if Some(sid) != self.active_id {
                self.send_msg(C_SWITCH, &sid.to_be_bytes());
                return;
            }
        }
        if !popup.used_alt {
            if let Some(sid) = self.active_id {
                self.send_msg(C_SWITCH, &sid.to_be_bytes());
            }
        }
    }

    fn handle_popup_input(&mut self, data: &[u8]) {
        if self.popup.as_ref().is_some_and(|p| p.editing.is_some()) {
            self.handle_popup_edit_input(data);
            return;
        }
        self.inbuf.extend_from_slice(data);
        let buf = std::mem::take(&mut self.inbuf);
        let mut pos = 0usize;
        while pos < buf.len() && self.popup.is_some() {
            let b = buf[pos];
            if b == 0x1b {
                if pos + 1 >= buf.len() {
                    self.close_popup(None);
                    return;
                }
                match parse_input_escape(&buf, pos, true) {
                    Ok(len) => {
                        let end = (pos + len).min(buf.len());
                        let tok = &buf[pos..end];
                        if tok == b"\x1b" || is_ctrl_o_token(tok) {
                            self.close_popup(None);
                            return;
                        }
                        match tok {
                            b"\x1b[A" | b"\x1bOA" | b"\x1b[D" | b"\x1bOD" => {
                                self.move_popup_selection(-1)
                            },
                            b"\x1b[B" | b"\x1bOB" | b"\x1b[C" | b"\x1bOC" => {
                                self.move_popup_selection(1)
                            },
                            b"\x1b[H" | b"\x1bOH" | b"\x1b[1~" => self.set_popup_selection(0),
                            b"\x1b[F" | b"\x1bOF" | b"\x1b[4~" => {
                                let last = self.sessions.len().saturating_sub(1);
                                self.set_popup_selection(last);
                            },
                            _ => {},
                        }
                        pos = end;
                    },
                    Err(()) => {
                        self.inbuf = buf[pos..].to_vec();
                        return;
                    },
                }
            } else {
                pos += 1;
                match b {
                    0x0d | 0x0a => {
                        let sid = self
                            .popup
                            .as_ref()
                            .and_then(|p| self.sessions.get(p.selected))
                            .map(|s| s.id);
                        self.close_popup(sid);
                        return;
                    },
                    0x03 | 0x0f => {
                        self.close_popup(None);
                        return;
                    },
                    0x0e => self.move_popup_selection(1),
                    0x10 => self.move_popup_selection(-1),
                    b'j' | b'J' => self.move_popup_selection(1),
                    b'k' | b'K' => self.move_popup_selection(-1),
                    b'g' => self.set_popup_selection(0),
                    b'G' => {
                        let last = self.sessions.len().saturating_sub(1);
                        self.set_popup_selection(last);
                    },
                    b'd' => {
                        self.close_popup(None);
                        self.running = false;
                        return;
                    },
                    b'r' => {
                        let idx = self.popup.as_ref().map(|p| p.selected).unwrap_or(0);
                        if idx < self.sessions.len() {
                            self.start_popup_rename_from_index(idx);
                        }
                        return;
                    },
                    _ => {},
                }
            }
        }
    }

    fn start_popup_rename_from_index(&mut self, index: usize) {
        let Some(original) = self.sessions.get(index).map(|s| s.name.clone()) else {
            return;
        };
        if let Some(popup) = self.popup.as_mut() {
            popup.selected = index;
            popup.editing = Some(InputMode {
                chars: String::new(),
                original,
                pending_utf8: Vec::new(),
            });
        }
        self.inbuf.clear();
        self.esc_deadline = None;
        self.adjust_popup_scroll();
        self.draw_popup();
    }

    fn submit_popup_rename(&mut self) {
        let Some((selected, edit)) = self
            .popup
            .as_mut()
            .and_then(|p| p.editing.take().map(|e| (p.selected, e)))
        else {
            return;
        };
        let name = edit.chars.trim().to_owned();
        if let Some(sid) = self.sessions.get(selected).map(|s| s.id) {
            if !name.is_empty() {
                let nb = name.as_bytes();
                let mut payload = Vec::with_capacity(4 + nb.len());
                payload.extend_from_slice(&sid.to_be_bytes());
                payload.extend_from_slice(nb);
                self.send_msg(C_RENAME, &payload);
            }
        }
        self.close_popup(None);
    }

    fn handle_popup_edit_input(&mut self, data: &[u8]) {
        let mut changed = false;
        let mut i = 0usize;
        let n = data.len();
        while i < n && self.popup.as_ref().is_some_and(|p| p.editing.is_some()) {
            let b = data[i];
            if b == 0x1b {
                if i + 1 < n && (data[i + 1] == b'[' || data[i + 1] == b'O') {
                    if data[i + 1] == b'O' {
                        i += 3;
                    } else {
                        let mut k = i + 2;
                        while k < n && !(0x40..=0x7e).contains(&data[k]) {
                            k += 1;
                        }
                        i = k + 1;
                    }
                    continue;
                }
                if let Some(popup) = self.popup.as_mut() {
                    popup.editing = None;
                }
                changed = true;
                break;
            }
            match b {
                0x0d | 0x0a => {
                    self.submit_popup_rename();
                    return;
                },
                0x7f | 0x08 => {
                    if let Some(edit) = self.popup.as_mut().and_then(|p| p.editing.as_mut()) {
                        if !edit.chars.is_empty() {
                            edit.chars.pop();
                            changed = true;
                        }
                    }
                    i += 1;
                    continue;
                },
                0x03 => {
                    if let Some(popup) = self.popup.as_mut() {
                        popup.editing = None;
                    }
                    changed = true;
                    break;
                },
                0x15 => {
                    if let Some(edit) = self.popup.as_mut().and_then(|p| p.editing.as_mut()) {
                        if !edit.chars.is_empty() {
                            edit.chars.clear();
                            changed = true;
                        }
                    }
                    i += 1;
                    continue;
                },
                _ if b < 0x20 => {
                    i += 1;
                    continue;
                },
                _ => {
                    if let Some(edit) = self.popup.as_mut().and_then(|p| p.editing.as_mut()) {
                        edit.pending_utf8.push(b);
                        loop {
                            if edit.pending_utf8.is_empty() {
                                break;
                            }
                            match std::str::from_utf8(&edit.pending_utf8) {
                                Ok(s) => {
                                    edit.chars.push_str(s);
                                    edit.pending_utf8.clear();
                                    changed = true;
                                    break;
                                },
                                Err(e) => {
                                    let valid = e.valid_up_to();
                                    if valid > 0 {
                                        let s = unsafe {
                                            std::str::from_utf8_unchecked(
                                                &edit.pending_utf8[..valid],
                                            )
                                        };
                                        edit.chars.push_str(s);
                                        changed = true;
                                        edit.pending_utf8.drain(..valid);
                                        continue;
                                    }
                                    if let Some(err_len) = e.error_len() {
                                        let n = err_len.min(edit.pending_utf8.len());
                                        edit.pending_utf8.drain(..n);
                                        continue;
                                    }
                                    break;
                                },
                            }
                        }
                    }
                    i += 1;
                },
            }
        }
        if changed {
            self.draw_popup();
        }
    }

    fn handle_message(&mut self, mtype: u32, payload: &[u8]) {
        match mtype {
            S_SESSIONS => {
                self.sessions = parse_sessions(payload);
            },
            S_HISTORY => {
                if self.skip_history_once {
                    self.skip_history_once = false;
                    return;
                }
                if let Some((sid, data)) = parse_history(payload) {
                    self.begin_replay(sid, data);
                }
            },
            S_OUTPUT => {
                if payload.len() >= 4 {
                    let sid = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                    if Some(sid) == self.active_id {
                        self.process_output(&payload[4..]);
                    }
                }
            },
            S_EXIT => {
                self.running = false;
            },
            S_ERROR => {
                log_daemon(&format!(
                    "client error: {}",
                    String::from_utf8_lossy(payload)
                ));
            },
            S_TEXT => {},
            _ => {},
        }
    }

    fn process_socket_data(&mut self) {
        let mut buf = std::mem::take(&mut self.sock_buf);
        loop {
            if self.replay.is_some() || !self.running {
                break;
            }
            let mut tmp = [0u8; 65536];
            match self.sock.read(&mut tmp) {
                Ok(0) => {
                    self.running = false;
                    break;
                },
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.running = false;
                    break;
                },
            }
            let mut consumed = 0usize;
            while buf.len() - consumed >= 8 && self.replay.is_none() && self.running {
                let mtype =
                    u32::from_be_bytes(buf[consumed..consumed + 4].try_into().unwrap());
                let mlen =
                    u32::from_be_bytes(buf[consumed + 4..consumed + 8].try_into().unwrap())
                        as usize;
                if mlen > MAX_FRAME {
                    self.running = false;
                    break;
                }
                if buf.len() - consumed < 8 + mlen {
                    break;
                }
                let start = consumed + 8;
                let end = start + mlen;
                self.handle_message(mtype, &buf[start..end]);
                consumed = end;
            }
            if consumed > 0 {
                buf.drain(..consumed);
            }
            if self.replay.is_some() || !self.running {
                break;
            }
        }
        self.sock_buf = buf;
    }

    fn setup_terminal(&mut self) -> io::Result<()> {
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut orig) } != 0 {
            return Err(io::Error::last_os_error());
        }
        self.orig_termios = Some(orig);
        let mut raw = orig;
        unsafe {
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn install_signals(&self) {
        unsafe {
            libc::signal(libc::SIGWINCH, on_winch as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
            libc::signal(libc::SIGHUP, on_hup as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
        }
    }

    fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        self.clear_shell_state_link();
        if self.exit_on_signal {
            self.send_msg(C_SHUTDOWN, &[u8::from(self.shutdown_preserve)]);
        } else {
            self.send_msg(C_DETACH, &[]);
        }
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
        let alt_leave = if self.popup.is_some() { "\x1b[?1049l" } else { "" };
        let seq = format!("{alt_leave}\x1b[0m\x1b[?25h\x1b[r\x1b[{};1H\r\n", self.rows);
        let _ = write_all_fd(1, seq.as_bytes());
        if let Some(orig) = self.orig_termios.take() {
            unsafe {
                libc::tcsetattr(0, libc::TCSADRAIN, &orig);
            }
        }
        unsafe {
            libc::signal(libc::SIGWINCH, libc::SIG_DFL);
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
        }
    }

    fn run_loop(&mut self) {
        loop {
            if !self.running {
                break;
            }
            if SIGNAL_STOP.swap(false, Ordering::SeqCst) {
                self.exit_on_signal = true;
                self.shutdown_preserve = true;
                self.running = false;
                break;
            }
            if SIGNAL_HUP.swap(false, Ordering::SeqCst) {
                // 关闭窗口通常只发 SIGHUP；系统关机可能同时发 SIGTERM，
                // 短暂等待以区分“显式关闭终端”和“关机/重启”。
                let deadline = Instant::now() + Duration::from_millis(200);
                while Instant::now() < deadline {
                    if SIGNAL_STOP.swap(false, Ordering::SeqCst) {
                        self.shutdown_preserve = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                self.exit_on_signal = true;
                self.running = false;
                break;
            }
            if SIGNAL_WINCH.swap(false, Ordering::SeqCst) {
                self.handle_resize();
            }

            let mut timeout = 50i32;
            if let Some(deadline) = self.esc_deadline {
                let now = Instant::now();
                if now >= deadline {
                    self.flush_incomplete_input();
                    self.esc_deadline = None;
                } else {
                    timeout = timeout.min(deadline.duration_since(now).as_millis().max(1) as i32);
                }
            }

            if self.popup.is_some() {
                let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
                let r = unsafe { libc::poll(&mut pfd, 1, timeout) };
                if r < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    self.running = false;
                    break;
                }
                if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    let mut buf = [0u8; 65536];
                    let n = unsafe {
                        libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                    };
                    if n <= 0 {
                        self.running = false;
                        break;
                    }
                    self.handle_stdin(&buf[..n as usize]);
                }
                continue;
            }

            if self.replay.is_some() {
                let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
                let r = unsafe { libc::poll(&mut pfd, 1, 0) };
                if r < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    self.running = false;
                    break;
                }
                if r > 0 && pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    let mut buf = [0u8; 65536];
                    let n = unsafe {
                        libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                    };
                    if n <= 0 {
                        self.running = false;
                        break;
                    }
                    self.handle_stdin(&buf[..n as usize]);
                }
                if self.popup.is_none() && self.replay.is_some() {
                    self.process_replay();
                    if self.replay.is_none() && self.running {
                        self.process_socket_data();
                        if !self.running {
                            break;
                        }
                    }
                }
                continue;
            }

            let mut pfds = [
                libc::pollfd {
                    fd: self.sock.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 },
            ];
            let r = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout) };
            if r < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                self.running = false;
                break;
            }
            if pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                self.process_socket_data();
                if !self.running {
                    break;
                }
            }
            if pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let mut buf = [0u8; 65536];
                let n = unsafe {
                    libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                };
                if n <= 0 {
                    self.running = false;
                    break;
                }
                self.handle_stdin(&buf[..n as usize]);
            }
            if self.running {
                if let Some(deadline) = self.esc_deadline {
                    if Instant::now() >= deadline {
                        self.flush_incomplete_input();
                        self.esc_deadline = None;
                    }
                }
            }
        }
    }
}

fn peer_pid(sock: &UnixStream) -> Option<i32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if r == 0 {
        Some(cred.pid)
    } else {
        None
    }
}

fn display_path(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    if let Some(home) = env::var_os("HOME") {
        let home = home.to_string_lossy();
        if path == home.as_ref() {
            return "~".to_owned();
        }
        if let Some(rest) = path.strip_prefix(home.as_ref()).and_then(|r| r.strip_prefix('/')) {
            return format!("~/{rest}");
        }
    }
    path.to_owned()
}

fn truncate_left_to_width(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if str_width(s) <= width {
        return s.to_owned();
    }
    if width == 1 {
        return "…".to_owned();
    }
    format!("…{}", fit_suffix(s, width - 1))
}

fn fallback_proc_map(daemon_pid: i32, sessions: &[SessionInfo]) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir("/proc") else { return map };
    let mut shell_by_name: HashMap<String, i32> = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<i32>() else { continue };
        let Some((ppid, _)) = proc_stat_ppid_tpgid(pid) else { continue };
        if ppid != daemon_pid {
            continue;
        }
        let env = fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        for part in env.split(|&b| b == 0) {
            if let Some(rest) = part.strip_prefix(b"TM_SESSION=") {
                shell_by_name.insert(String::from_utf8_lossy(rest).into_owned(), pid);
            }
        }
    }
    for s in sessions {
        let Some(&shell_pid) = shell_by_name.get(&s.name) else { continue };
        let (_, tpgid) = proc_stat_ppid_tpgid(shell_pid).unwrap_or((0, 0));
        let target = if tpgid > 0 { tpgid } else { shell_pid };
        let desc = describe_pgid(target);
        if !desc.is_empty() {
            map.insert(s.id, desc);
        }
    }
    map
}

fn refresh_session_info() -> Option<Vec<SessionInfo>> {
    let mut sock = UnixStream::connect(sock_path()).ok()?;
    let daemon_pid = peer_pid(&sock);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    sock.write_all(&pack_msg(C_LIST, &[])).ok()?;
    let mut sessions: Option<Vec<SessionInfo>> = None;
    let mut procs = None;
    let mut paths = None;
    loop {
        match recv_frame_blocking(&mut sock) {
            Ok((S_SESSIONS, payload)) => {
                sessions = Some(parse_sessions(&payload));
                if procs.is_some() && paths.is_some() {
                    break;
                }
            },
            Ok((S_PROCESS, payload)) => {
                procs = Some(parse_info_map(&payload));
                if sessions.is_some() && paths.is_some() {
                    break;
                }
            },
            Ok((S_PATH, payload)) => {
                paths = Some(parse_info_map(&payload));
                if sessions.is_some() && procs.is_some() {
                    break;
                }
            },
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    let mut list = sessions?;
    if let Some(map) = procs {
        for s in &mut list {
            if let Some(proc) = map.get(&s.id) {
                s.proc = proc.clone();
            }
        }
    }
    if let Some(map) = paths {
        for s in &mut list {
            if let Some(path) = map.get(&s.id) {
                s.path = path.clone();
            }
        }
    }
    if list.iter().any(|s| s.proc.is_empty()) {
        if let Some(daemon_pid) = daemon_pid {
            let fallback = fallback_proc_map(daemon_pid, &list);
            for s in &mut list {
                if s.proc.is_empty() {
                    if let Some(proc) = fallback.get(&s.id) {
                        s.proc = proc.clone();
                    }
                }
            }
        }
    }
    Some(list)
}

fn query_has_sessions() -> bool {
    let Ok(mut sock) = UnixStream::connect(sock_path()) else { return false };
    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
    if sock.write_all(&pack_msg(C_LIST, &[])).is_err() {
        return false;
    }
    match recv_frame_blocking(&mut sock) {
        Ok((S_SESSIONS, payload)) => !parse_sessions(&payload).is_empty(),
        _ => false,
    }
}

pub fn run_client(create_new: bool) -> i32 {
    if unsafe { libc::isatty(0) } != 1 || unsafe { libc::isatty(1) } != 1 {
        eprintln!("tm 需要在终端中运行");
        return 1;
    }
    let sock = match connect_or_start() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tm: {e}");
            return 1;
        },
    };
    let create_after_attach = create_new && query_has_sessions();
    SIGNAL_WINCH.store(false, Ordering::SeqCst);
    SIGNAL_STOP.store(false, Ordering::SeqCst);
    SIGNAL_HUP.store(false, Ordering::SeqCst);
    let mut client = Client::new(sock);
    client.skip_history_once = create_after_attach;
    if let Err(e) = client.setup_terminal() {
        eprintln!("tm: {e}");
        return 1;
    }
    if client.sock.set_nonblocking(true).is_err() {
        client.cleanup();
        return 1;
    }
    client.install_signals();
    let mut payload = Vec::with_capacity(8 + 64);
    payload.extend_from_slice(&(client.rows as u32).to_be_bytes());
    payload.extend_from_slice(&(client.cols as u32).to_be_bytes());
    payload.extend_from_slice(&cwd_bytes());
    client.send_msg(C_ATTACH, &payload);
    if create_after_attach {
        let mut npayload = Vec::with_capacity(2 + 64);
        npayload.extend_from_slice(&0u16.to_be_bytes());
        npayload.extend_from_slice(&cwd_bytes());
        client.send_msg(C_NEW, &npayload);
    }
    if client.running {
        client.run_loop();
    }
    client.cleanup();
    0
}
