use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::term::{str_width, truncate_to_width, BarRenderer, InputMode, OutputParser, SGRState};
use crate::vterm::VTerm;
use crate::*;

static SIGNAL_WINCH: AtomicBool = AtomicBool::new(false);
static SIGNAL_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_winch(_: libc::c_int) {
    SIGNAL_WINCH.store(true, Ordering::SeqCst);
}

extern "C" fn on_stop(_: libc::c_int) {
    SIGNAL_STOP.store(true, Ordering::SeqCst);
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
}

fn popup_line(out: &mut Vec<u8>, row: usize, col: usize, style: &[u8], line: &str) {
    out.extend_from_slice(format!("\x1b[{row};{col}H").as_bytes());
    out.extend_from_slice(style);
    out.extend_from_slice(line.as_bytes());
    out.extend_from_slice(b"\x1b[0m");
}

fn pad_display(text: &str, width: usize) -> String {
    let mut out = truncate_to_width(text, width);
    let w = str_width(&out);
    if w < width {
        out.push_str(&" ".repeat(width - w));
    }
    out
}

fn is_ctrl_t_token(tok: &[u8]) -> bool {
    tok.starts_with(b"\x1b[116;5") && tok.ends_with(b"u")
}

fn is_ctrl_o_token(tok: &[u8]) -> bool {
    tok.starts_with(b"\x1b[111;5") && tok.ends_with(b"u")
}

fn is_terminal_reply(token: &[u8]) -> bool {
    if token.starts_with(b"\x1b[") && token.len() >= 3 {
        if matches!(*token.last().unwrap(), b'R' | b'n' | b'c' | b'y' | b'u') {
            return true;
        }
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
    sgr: SGRState,
    vterm: VTerm,
    sock_buf: Vec<u8>,
    inbuf: Vec<u8>,
    input_mode: Option<InputMode>,
    tm_mode: TmMode,
    pure_mode: bool,
    popup: Option<PopupState>,
    popup_resized: bool,
    running: bool,
    replaying: bool,
    cleaned: bool,
    initialized: bool,
    orig_termios: Option<libc::termios>,
    drop_responses_until: Instant,
    esc_deadline: Option<Instant>,
    state_link: Option<PathBuf>,
}

impl Client {
    fn new(sock: UnixStream, pure_mode: bool) -> Self {
        let (rows, cols) = get_term_size();
        let content_rows = if pure_mode { rows.max(1) } else { rows.saturating_sub(2).max(1) };
        Self {
            sock,
            rows,
            cols,
            sessions: Vec::new(),
            active_id: None,
            parser: OutputParser::new(),
            sgr: SGRState::new(),
            vterm: VTerm::new(content_rows, cols),
            sock_buf: Vec::new(),
            inbuf: Vec::new(),
            input_mode: None,
            tm_mode: TmMode::Normal,
            pure_mode,
            popup: None,
            popup_resized: false,
            running: true,
            replaying: false,
            cleaned: false,
            initialized: false,
            orig_termios: None,
            drop_responses_until: Instant::now(),
            esc_deadline: None,
            state_link: None,
        }
    }

    fn term_rows(&self) -> usize {
        if self.pure_mode {
            self.rows.max(1)
        } else {
            self.rows.saturating_sub(2).max(1)
        }
    }

    fn send_resize(&mut self) {
        let mut payload = Vec::with_capacity(9);
        payload.extend_from_slice(&(self.rows as u32).to_be_bytes());
        payload.extend_from_slice(&(self.cols as u32).to_be_bytes());
        payload.push(u8::from(self.pure_mode));
        self.send_msg(C_RESIZE, &payload);
    }

    fn set_pure_mode(&mut self, pure: bool) {
        if self.pure_mode == pure {
            return;
        }
        self.pure_mode = pure;
        let (mut cur_r, mut cur_c) = self.vterm.cursor();
        self.vterm.resize(self.term_rows(), self.cols);
        cur_r = cur_r.min(self.term_rows().saturating_sub(1));
        cur_c = cur_c.min(self.cols.saturating_sub(1));
        let region = format!("\x1b[1;{}r", self.term_rows()).into_bytes();
        let cup = format!("\x1b[{};{}H", cur_r + 1, cur_c + 1).into_bytes();
        self.vterm.feed(&region);
        self.vterm.feed(&cup);
        let mut out = Vec::new();
        out.extend_from_slice(&region);
        if pure && self.rows >= 2 {
            out.extend_from_slice(format!("\x1b[{};1H\x1b[2K", self.rows - 1).as_bytes());
            out.extend_from_slice(format!("\x1b[{};1H\x1b[2K", self.rows).as_bytes());
        }
        out.extend_from_slice(&cup);
        if !pure {
            out.extend_from_slice(&self.draw_bar_bytes());
        }
        self.write_out(&out);
        self.send_resize();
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

    fn active_name(&self) -> String {
        self.sessions
            .iter()
            .find(|s| Some(s.id) == self.active_id)
            .map(|s| s.name.clone())
            .unwrap_or_default()
    }

    fn draw_bar_bytes(&self) -> Vec<u8> {
        if self.pure_mode {
            return Vec::new();
        }
        BarRenderer::render(
            self.rows,
            self.cols,
            &self.sessions,
            self.active_id,
            self.input_mode.as_ref(),
            self.vterm.cursor(),
            &self.sgr,
        )
    }

    fn draw_bar(&mut self) {
        let bar = self.draw_bar_bytes();
        self.write_out(&bar);
    }

    fn update_shell_state_link(&mut self, sid: u32) {
        let Some(window_id) = env::var_os("ALACRITTY_WINDOW_ID") else { return };
        let runtime = env::var_os("TM_STATE_DIR")
            .or_else(|| env::var_os("XDG_RUNTIME_DIR"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let link = runtime.join(format!("alacritty-zsh-{}.state", window_id.to_string_lossy()));
        let target = format!("tm-shell-{sid}.state");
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

    fn start_replay(&mut self, sid: u32, data: &[u8]) {
        self.replaying = true;
        self.write_out(b"\x1bc");
        self.vterm = VTerm::new(self.term_rows(), self.cols);
        self.parser = OutputParser::new();
        self.sgr.reset();
        self.input_mode = None;
        self.inbuf.clear();
        self.esc_deadline = None;
        let region = format!("\x1b[1;{}r", self.term_rows()).into_bytes();
        self.vterm.feed(&region);
        self.write_out(&region);

        for piece in data.chunks(65536) {
            let filtered = self.parser.feed(piece, true, self.term_rows(), &mut self.sgr);
            if !filtered.is_empty() {
                self.vterm.feed(&filtered);
                self.write_out(&filtered);
            }
        }
        let leftover = self.parser.flush_pending();
        if !leftover.is_empty() {
            self.vterm.feed(&leftover);
            self.write_out(&leftover);
        }

        self.active_id = Some(sid);
        self.update_shell_state_link(sid);
        self.initialized = true;
        self.drop_responses_until = Instant::now() + Duration::from_millis(500);
        self.replaying = false;
        self.draw_bar();
    }

    fn process_output(&mut self, data: &[u8]) {
        if self.replaying {
            return;
        }
        let filtered = self.parser.feed(data, false, self.term_rows(), &mut self.sgr);
        let mut out = Vec::new();
        if !filtered.is_empty() {
            self.vterm.feed(&filtered);
            out.extend_from_slice(&filtered);
        }
        if self.parser.pending.is_empty() {
            out.extend_from_slice(&self.draw_bar_bytes());
        }
        self.write_out(&out);
    }

    fn handle_resize(&mut self) {
        let (new_rows, new_cols) = get_term_size();
        if new_rows == self.rows && new_cols == self.cols {
            return;
        }
        if self.popup.is_some() {
            self.rows = new_rows;
            self.cols = new_cols;
            self.vterm.resize(self.term_rows(), self.cols);
            self.send_resize();
            self.popup_resized = true;
            self.adjust_popup_scroll();
            self.draw_popup();
            return;
        }
        let old_rows = self.rows;
        self.rows = new_rows;
        self.cols = new_cols;
        let (mut cur_r, mut cur_c) = self.vterm.cursor();
        self.vterm.resize(self.term_rows(), self.cols);
        cur_r = cur_r.min(self.term_rows().saturating_sub(1));
        cur_c = cur_c.min(self.cols.saturating_sub(1));
        let region = format!("\x1b[1;{}r", self.term_rows()).into_bytes();
        let cup = format!("\x1b[{};{}H", cur_r + 1, cur_c + 1).into_bytes();
        let clear_old_bar = if !self.pure_mode && old_rows < self.rows {
            format!("\x1b[{old_rows};1H\x1b[2K").into_bytes()
        } else {
            Vec::new()
        };
        self.vterm.feed(&region);
        self.vterm.feed(&cup);
        let mut out = Vec::new();
        out.extend_from_slice(&region);
        out.extend_from_slice(&clear_old_bar);
        out.extend_from_slice(&cup);
        out.extend_from_slice(&self.draw_bar_bytes());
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
        } else if self.input_mode.is_some() {
            self.handle_input_mode(data);
        } else {
            self.inbuf.extend_from_slice(data);
            self.process_normal_input(false);
        }
    }

    fn flush_incomplete_input(&mut self) {
        if self.input_mode.is_some() || self.inbuf.is_empty() {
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
                        self.open_popup();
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
                                self.open_popup();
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
                    if self.input_mode.is_some() {
                        let rest = buf[pos..].to_vec();
                        if !rest.is_empty() {
                            self.handle_input_mode(&rest);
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
            b"\x1b[D" | b"\x1bOD" => self.switch_relative(-1),
            b"\x1b[C" | b"\x1bOC" => self.switch_relative(1),
            b"\x1b[A" | b"\x1bOA" => self.switch_relative(-1),
            b"\x1b[B" | b"\x1bOB" => self.switch_relative(1),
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
            self.open_popup();
            return;
        }
        if matches!(b, 0x03 | 0x0d | 0x0a) {
            self.tm_mode = TmMode::Normal;
            return;
        }
        match self.tm_mode {
            TmMode::Tab => match b {
                b'h' | b'k' => self.switch_relative(-1),
                b'l' | b'j' => self.switch_relative(1),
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
                    if self.active_id.is_some() {
                        self.start_input_mode();
                    }
                },
                b'1'..=b'9' => {
                    self.tm_mode = TmMode::Normal;
                    self.switch_index((b - b'1') as usize);
                },
                b'z' => {
                    self.tm_mode = TmMode::Normal;
                    self.set_pure_mode(!self.pure_mode);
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

    fn open_popup(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        let selected = self
            .sessions
            .iter()
            .position(|s| Some(s.id) == self.active_id)
            .unwrap_or(0);
        let used_alt = !self.parser.alt_screen;
        self.popup = Some(PopupState { selected, scroll: 0, used_alt });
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
        let max_name = self
            .sessions
            .iter()
            .skip(scroll)
            .take(visible)
            .map(|s| str_width(&s.name))
            .max()
            .unwrap_or(0);
        let title = format!(" 会话列表 ({n}) ");
        let hint = " ↑/↓/k/j 选择  Enter 切换  Esc 取消  d 分离 ";
        let preferred = (max_name + 8).max(str_width(hint)).max(str_width(&title) + 2);
        let max_w = self.cols.saturating_sub(4).max(8);
        let w = preferred.min(max_w).max(8).min(self.cols);
        let inner = w.saturating_sub(2);
        let height = visible + 4;
        let y0 = self.rows.saturating_sub(height) / 2 + 1;
        let x0 = self.cols.saturating_sub(w) / 2 + 1;

        let title_style: &[u8] = b"\x1b[1;38;2;136;192;208;48;2;46;52;64m";
        let border_style: &[u8] = b"\x1b[22;38;2;136;192;208;48;2;46;52;64m";
        let item_style: &[u8] = b"\x1b[22;38;2;216;222;233;48;2;46;52;64m";
        let active_style: &[u8] = b"\x1b[1;38;2;163;190;140;48;2;46;52;64m";
        let selected_style: &[u8] = b"\x1b[1;38;2;46;52;64;48;2;136;192;208m";
        let hint_style: &[u8] = b"\x1b[22;38;2;129;161;193;48;2;46;52;64m";

        let title_disp = truncate_to_width(&title, inner.saturating_sub(1));
        let fill = inner.saturating_sub(1 + str_width(&title_disp));
        let top = format!("┌─{}{}┐", title_disp, "─".repeat(fill));
        popup_line(&mut out, y0, x0, title_style, &top);

        for i in 0..visible {
            let idx = scroll + i;
            let Some(sess) = self.sessions.get(idx) else { break };
            let is_active = Some(sess.id) == self.active_id;
            let is_selected = idx == selected;
            let marker = if is_active { "●" } else { " " };
            let name = truncate_to_width(&sess.name, inner.saturating_sub(3));
            let content = pad_display(&format!(" {marker} {name}"), inner);
            let line = format!("│{content}│");
            let style = if is_selected {
                selected_style
            } else if is_active {
                active_style
            } else {
                item_style
            };
            popup_line(&mut out, y0 + 1 + i, x0, style, &line);
        }
        let sep = format!("├{}┤", "─".repeat(inner));
        popup_line(&mut out, y0 + 1 + visible, x0, border_style, &sep);
        let hint_content = pad_display(hint, inner);
        popup_line(
            &mut out,
            y0 + 2 + visible,
            x0,
            hint_style,
            &format!("│{hint_content}│"),
        );
        let bottom = format!("└{}┘", "─".repeat(inner));
        popup_line(&mut out, y0 + 3 + visible, x0, border_style, &bottom);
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
                let (mut cr, mut cc) = self.vterm.cursor();
                cr = cr.min(self.term_rows().saturating_sub(1));
                cc = cc.min(self.cols.saturating_sub(1));
                let region = format!("\x1b[1;{}r", self.term_rows()).into_bytes();
                let cup = format!("\x1b[{};{}H", cr + 1, cc + 1).into_bytes();
                self.vterm.feed(&region);
                self.vterm.feed(&cup);
                out.extend_from_slice(&region);
                out.extend_from_slice(&cup);
                out.extend_from_slice(&self.draw_bar_bytes());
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
                        self.close_popup(None);
                        if self.active_id.is_some() {
                            self.start_input_mode();
                        }
                        return;
                    },
                    _ => {},
                }
            }
        }
    }

    fn start_input_mode(&mut self) {
        if self.pure_mode {
            self.set_pure_mode(false);
        }
        let original = self.active_name();
        self.input_mode = Some(InputMode {
            chars: String::new(),
            original,
            pending_utf8: Vec::new(),
        });
        self.inbuf.clear();
        self.esc_deadline = None;
        self.draw_bar();
    }

    fn cancel_input_mode(&mut self) {
        self.input_mode = None;
        self.draw_bar();
    }

    fn submit_input_mode(&mut self) {
        let Some(mode) = self.input_mode.take() else { return };
        let name = mode.chars.trim().to_owned();
        if let Some(sid) = self.active_id {
            if !name.is_empty() {
                let nb = name.as_bytes();
                let mut payload = Vec::with_capacity(4 + nb.len());
                payload.extend_from_slice(&sid.to_be_bytes());
                payload.extend_from_slice(nb);
                self.send_msg(C_RENAME, &payload);
            }
        }
        self.draw_bar();
    }

    fn handle_input_mode(&mut self, data: &[u8]) {
        let mut changed = false;
        let mut i = 0usize;
        let n = data.len();
        while i < n && self.input_mode.is_some() {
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
                self.cancel_input_mode();
                return;
            }
            match b {
                0x0d | 0x0a => {
                    self.submit_input_mode();
                    return;
                },
                0x7f | 0x08 => {
                    if let Some(mode) = self.input_mode.as_mut() {
                        if !mode.chars.is_empty() {
                            mode.chars.pop();
                            changed = true;
                        }
                    }
                    i += 1;
                    continue;
                },
                0x03 => {
                    self.cancel_input_mode();
                    return;
                },
                0x15 => {
                    if let Some(mode) = self.input_mode.as_mut() {
                        if !mode.chars.is_empty() {
                            mode.chars.clear();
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
                    if let Some(mode) = self.input_mode.as_mut() {
                        mode.pending_utf8.push(b);
                        loop {
                            if mode.pending_utf8.is_empty() {
                                break;
                            }
                            match std::str::from_utf8(&mode.pending_utf8) {
                                Ok(s) => {
                                    mode.chars.push_str(s);
                                    mode.pending_utf8.clear();
                                    changed = true;
                                    break;
                                },
                                Err(e) => {
                                    let valid = e.valid_up_to();
                                    if valid > 0 {
                                        let s = unsafe {
                                            std::str::from_utf8_unchecked(
                                                &mode.pending_utf8[..valid],
                                            )
                                        };
                                        mode.chars.push_str(s);
                                        changed = true;
                                        mode.pending_utf8.drain(..valid);
                                        continue;
                                    }
                                    if let Some(err_len) = e.error_len() {
                                        let n = err_len.min(mode.pending_utf8.len());
                                        mode.pending_utf8.drain(..n);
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
        if changed && self.input_mode.is_some() {
            self.draw_bar();
        }
    }

    fn handle_message(&mut self, mtype: u32, payload: &[u8]) {
        match mtype {
            S_SESSIONS => {
                self.sessions = parse_sessions(payload);
                if !self.initialized {
                    return;
                }
                if self.active_id.is_some()
                    && self.sessions.iter().all(|s| Some(s.id) != self.active_id)
                {
                    // A history/exit message follows.
                } else if !self.replaying {
                    self.draw_bar();
                }
            },
            S_HISTORY => {
                if let Some((sid, data)) = parse_history(payload) {
                    self.start_replay(sid, &data);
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
        loop {
            let mut tmp = [0u8; 65536];
            match self.sock.read(&mut tmp) {
                Ok(0) => {
                    self.running = false;
                    return;
                },
                Ok(n) => self.sock_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.running = false;
                    return;
                },
            }
            while self.sock_buf.len() >= 8 {
                let mtype = u32::from_be_bytes(self.sock_buf[0..4].try_into().unwrap());
                let mlen = u32::from_be_bytes(self.sock_buf[4..8].try_into().unwrap()) as usize;
                if mlen > MAX_FRAME {
                    self.running = false;
                    return;
                }
                if self.sock_buf.len() < 8 + mlen {
                    break;
                }
                let payload = self.sock_buf[8..8 + mlen].to_vec();
                self.sock_buf.drain(..8 + mlen);
                self.handle_message(mtype, &payload);
                if !self.running {
                    return;
                }
            }
        }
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
            libc::signal(libc::SIGHUP, on_stop as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
        }
    }

    fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        self.clear_shell_state_link();
        let detach = pack_msg(C_DETACH, &[]);
        let _ = self.sock.write(&detach);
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

pub fn run_client(initial_pure: bool) -> i32 {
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
    SIGNAL_WINCH.store(false, Ordering::SeqCst);
    SIGNAL_STOP.store(false, Ordering::SeqCst);
    let mut client = Client::new(sock, initial_pure);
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
    if initial_pure {
        client.send_resize();
    }
    if client.running {
        client.run_loop();
    }
    client.cleanup();
    0
}
