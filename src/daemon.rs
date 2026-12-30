use std::collections::{HashMap, VecDeque};
use std::env;
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::*;

static SIGCHLD_FLAG: AtomicBool = AtomicBool::new(false);
static STOP_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn on_chld(_: libc::c_int) {
    SIGCHLD_FLAG.store(true, Ordering::SeqCst);
}

extern "C" fn on_stop(_: libc::c_int) {
    STOP_FLAG.store(true, Ordering::SeqCst);
}

struct History {
    buf: Vec<u8>,
    cap: usize,
    start: usize,
    size: usize,
    wrapped: bool,
}

impl History {
    fn new(cap: usize) -> Self {
        let cap = cap.max(1024);
        Self { buf: vec![0u8; cap], cap, start: 0, size: 0, wrapped: false }
    }

    fn append(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= self.cap {
            self.buf[..self.cap].copy_from_slice(&data[data.len() - self.cap..]);
            self.start = 0;
            self.size = self.cap;
            self.wrapped = true;
            return;
        }
        let end = (self.start + self.size) % self.cap;
        let first = data.len().min(self.cap - end);
        self.buf[end..end + first].copy_from_slice(&data[..first]);
        let second = data.len() - first;
        if second > 0 {
            self.buf[..second].copy_from_slice(&data[first..]);
        }
        if self.size + data.len() > self.cap {
            let drop = self.size + data.len() - self.cap;
            self.start = (self.start + drop) % self.cap;
            self.size = self.cap;
            self.wrapped = true;
        } else {
            self.size += data.len();
        }
    }

    fn parts(&self) -> (&[u8], &[u8]) {
        if self.size == 0 {
            return (&[], &[]);
        }
        let first_len = (self.cap - self.start).min(self.size);
        let mut p1: &[u8] = &self.buf[self.start..self.start + first_len];
        let mut p2: &[u8] =
            if self.size > first_len { &self.buf[..self.size - first_len] } else { &[] };
        if self.wrapped {
            if let Some(pos) = p1.iter().position(|&b| b == b'\n') {
                p1 = &p1[pos + 1..];
            } else if let Some(pos) = p2.iter().position(|&b| b == b'\n') {
                p1 = &p1[p1.len()..];
                p2 = &p2[pos + 1..];
            } else {
                p1 = &p1[p1.len()..];
                p2 = &p2[p2.len()..];
            }
        }
        (p1, p2)
    }

    fn snapshot_frame(&self, sid: u32) -> Vec<u8> {
        let (p1, p2) = self.parts();
        let dlen = p1.len() + p2.len();
        let mut out = Vec::with_capacity(8 + 8 + dlen);
        out.extend_from_slice(&S_HISTORY.to_be_bytes());
        out.extend_from_slice(&((8 + dlen) as u32).to_be_bytes());
        out.extend_from_slice(&sid.to_be_bytes());
        out.extend_from_slice(&(dlen as u32).to_be_bytes());
        out.extend_from_slice(p1);
        out.extend_from_slice(p2);
        out
    }
}

struct Session {
    id: u32,
    name: String,
    pid: i32,
    master: RawFd,
    rows: usize,
    cols: usize,
    _cwd: String,
    history: History,
    outbuf: Vec<u8>,
}

struct DClient {
    sock: UnixStream,
    inbuf: Vec<u8>,
    outq: VecDeque<Vec<u8>>,
    out_off: usize,
    active_id: Option<u32>,
    rows: usize,
    cols: usize,
    closing: bool,
}

struct Daemon {
    listener: UnixListener,
    sessions: HashMap<u32, Session>,
    order: Vec<u32>,
    clients: HashMap<RawFd, DClient>,
    next_id: u32,
    last_active: Option<u32>,
    _lock_file: File,
}

#[derive(Clone, Copy)]
enum Source {
    Listen,
    Client(RawFd),
    Session(u32),
}

fn describe_process(sess: &Session) -> String {
    let mut pgid = unsafe { libc::tcgetpgrp(sess.master) };
    if pgid <= 0 {
        pgid = sess.pid;
    }
    describe_pgid(pgid)
}

fn describe_path(sess: &Session) -> String {
    fs::read_link(format!("/proc/{}/cwd", sess.pid))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl Daemon {
    fn next_name(&self) -> String {
        let mut n = 1u32;
        loop {
            let name = n.to_string();
            if !self.sessions.values().any(|s| s.name == name) {
                return name;
            }
            n += 1;
        }
    }

    fn unique_name(&self, name: &str) -> String {
        let mut filtered: String = name
            .trim()
            .chars()
            .filter(|ch| (*ch as u32) >= 32 && !matches!(ch, '\r' | '\n' | '\t'))
            .collect();
        if filtered.is_empty() {
            return self.next_name();
        }
        if filtered.chars().count() > 64 {
            filtered = filtered.chars().take(64).collect();
        }
        if !self.sessions.values().any(|s| s.name == filtered) {
            return filtered;
        }
        let base = filtered;
        let mut i = 2u32;
        loop {
            let candidate = format!("{base}-{i}");
            if !self.sessions.values().any(|s| s.name == candidate) {
                return candidate;
            }
            i += 1;
        }
    }

    fn spawn_shell(
        &mut self,
        name: String,
        cwd: &str,
        rows: usize,
        cols: usize,
    ) -> io::Result<u32> {
        let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_owned());
        let sid = self.next_id;
        self.next_id = self.next_id.saturating_add(1);

        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        if master < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            if libc::grantpt(master) != 0 || libc::unlockpt(master) != 0 {
                let err = io::Error::last_os_error();
                libc::close(master);
                return Err(err);
            }
        }
        let name_ptr = unsafe { libc::ptsname(master) };
        if name_ptr.is_null() {
            unsafe { libc::close(master) };
            return Err(io::Error::last_os_error());
        }
        let slave_path = unsafe { CStr::from_ptr(name_ptr) }.to_owned();
        let slave_fd = unsafe {
            libc::open(slave_path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY)
        };
        if slave_fd < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(master) };
            return Err(err);
        }
        set_winsize(slave_fd, rows.max(1), cols.max(2));
        unsafe {
            libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(slave_fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }

        let actual_cwd = if !cwd.is_empty() && std::path::Path::new(cwd).is_dir() {
            cwd.to_owned()
        } else {
            env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| home_dir().to_string_lossy().into_owned())
        };

        let slave_file = unsafe { File::from_raw_fd(slave_fd) };
        let stdin_file = match slave_file.try_clone() {
            Ok(f) => f,
            Err(e) => {
                unsafe { libc::close(master) };
                return Err(e);
            },
        };
        let stdout_file = match slave_file.try_clone() {
            Ok(f) => f,
            Err(e) => {
                unsafe { libc::close(master) };
                return Err(e);
            },
        };

        let mut cmd = Command::new(&shell);
        cmd.current_dir(&actual_cwd)
            .env("PWD", &actual_cwd)
            .env("TM_SESSION", &name)
            .env("TM_SESSION_ID", sid.to_string());
        if let Some(inst) = instance_key() {
            cmd.env("TM_INSTANCE_ID", inst);
        }
        cmd.stdin(Stdio::from(stdin_file))
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(slave_file));
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                unsafe { libc::close(master) };
                return Err(e);
            },
        };
        let pid = child.id() as i32;
        drop(child);
        drop(cmd);
        unsafe {
            let flags = libc::fcntl(master, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }

        let sess = Session {
            id: sid,
            name,
            pid,
            master,
            rows: rows.max(1),
            cols: cols.max(2),
            _cwd: actual_cwd,
            history: History::new(history_limit()),
            outbuf: Vec::new(),
        };
        self.sessions.insert(sid, sess);
        self.order.push(sid);
        Ok(sid)
    }

    fn create_session(
        &mut self,
        requested_name: &str,
        cwd: &str,
        rows: usize,
        cols: usize,
    ) -> io::Result<u32> {
        let name = self.unique_name(requested_name);
        self.spawn_shell(name, cwd, rows, cols)
    }

    fn sessions_payload(&self) -> Vec<u8> {
        let list: Vec<(u32, String)> = self
            .order
            .iter()
            .filter_map(|sid| self.sessions.get(sid).map(|s| (*sid, s.name.clone())))
            .collect();
        paint_sessions(&list)
    }

    fn session_info_payload<F>(&self, f: F) -> Vec<u8>
    where
        F: Fn(&Session) -> String,
    {
        let list: Vec<(u32, String)> = self
            .order
            .iter()
            .filter_map(|sid| self.sessions.get(sid).map(|s| (*sid, f(s))))
            .collect();
        let mut out = Vec::new();
        out.extend_from_slice(&(list.len() as u32).to_be_bytes());
        for (sid, desc) in list {
            let b = desc.as_bytes();
            out.extend_from_slice(&sid.to_be_bytes());
            out.extend_from_slice(&(b.len() as u32).to_be_bytes());
            out.extend_from_slice(b);
        }
        out
    }

    fn queue_client(&mut self, fd: RawFd, mtype: u32, payload: &[u8]) {
        let msg = pack_msg(mtype, payload);
        if let Some(client) = self.clients.get_mut(&fd) {
            client.outq.push_back(msg);
        }
        self.flush_client(fd);
    }

    fn flush_client(&mut self, fd: RawFd) {
        loop {
            let res = {
                let Some(client) = self.clients.get_mut(&fd) else { return };
                let Some(front) = client.outq.front() else { break };
                if client.out_off >= front.len() {
                    client.outq.pop_front();
                    client.out_off = 0;
                    continue;
                }
                let slice = &front[client.out_off..];
                client.sock.write(slice)
            };
            match res {
                Ok(0) => {
                    self.remove_client(fd);
                    return;
                },
                Ok(n) => {
                    if let Some(client) = self.clients.get_mut(&fd) {
                        client.out_off += n;
                        if let Some(front) = client.outq.front() {
                            if client.out_off >= front.len() {
                                client.outq.pop_front();
                                client.out_off = 0;
                            }
                        }
                    }
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.remove_client(fd);
                    return;
                },
            }
        }
        let remove = self
            .clients
            .get(&fd)
            .map(|c| c.closing && c.outq.is_empty())
            .unwrap_or(false);
        if remove {
            self.remove_client(fd);
        }
    }

    fn remove_client(&mut self, fd: RawFd) {
        if let Some(client) = self.clients.remove(&fd) {
            let _ = client.sock.shutdown(std::net::Shutdown::Both);
        }
    }

    fn queue_sessions_all(&mut self) {
        let payload = self.sessions_payload();
        let fds: Vec<RawFd> = self.clients.keys().copied().collect();
        for fd in fds {
            let send = self.clients.get(&fd).map(|c| !c.closing).unwrap_or(false);
            if send {
                let msg = pack_msg(S_SESSIONS, &payload);
                if let Some(client) = self.clients.get_mut(&fd) {
                    client.outq.push_back(msg);
                }
                self.flush_client(fd);
            }
        }
    }

    fn resize_session(&mut self, sid: u32, rows: usize, cols: usize) {
        let rows = rows.max(1);
        let cols = cols.max(2);
        if let Some(sess) = self.sessions.get_mut(&sid) {
            if sess.rows == rows && sess.cols == cols {
                return;
            }
            sess.rows = rows;
            sess.cols = cols;
            set_winsize(sess.master, rows, cols);
        }
    }

    fn activate(&mut self, fd: RawFd, sid: u32, announce: bool) {
        let Some((rows, cols)) = self.clients.get(&fd).map(|c| (c.rows, c.cols)) else {
            return;
        };
        let Some(history_frame) =
            self.sessions.get(&sid).map(|s| s.history.snapshot_frame(sid))
        else {
            return;
        };
        if let Some(client) = self.clients.get_mut(&fd) {
            client.active_id = Some(sid);
        }
        self.last_active = Some(sid);
        self.resize_session(sid, rows, cols);
        let sessions_payload = if announce { Some(self.sessions_payload()) } else { None };
        if let Some(client) = self.clients.get_mut(&fd) {
            if let Some(payload) = sessions_payload {
                client.outq.push_back(pack_msg(S_SESSIONS, &payload));
            }
            client.outq.push_back(history_frame);
        }
        self.flush_client(fd);
    }

    fn fallback_session(&self, removed_sid: u32) -> Option<u32> {
        let remaining: Vec<u32> = self
            .order
            .iter()
            .copied()
            .filter(|sid| *sid != removed_sid && self.sessions.contains_key(sid))
            .collect();
        if remaining.is_empty() {
            return None;
        }
        if let Some(last) = self.last_active {
            if last != removed_sid && self.sessions.contains_key(&last) {
                return Some(last);
            }
        }
        Some(remaining[0])
    }

    fn remove_session(&mut self, sid: u32, kill_process: bool) {
        let Some(sess) = self.sessions.remove(&sid) else { return };
        let _ = fs::remove_file(state_dir().join(state_file_name(sid)));
        self.order.retain(|s| *s != sid);
        unsafe {
            libc::close(sess.master);
        }
        if kill_process {
            unsafe {
                if libc::killpg(sess.pid, libc::SIGHUP) != 0 {
                    libc::kill(sess.pid, libc::SIGHUP);
                }
            }
        }
        if self.last_active == Some(sid) {
            self.last_active = None;
        }
        let payload = self.sessions_payload();
        let empty_payload = paint_sessions(&[]);
        let fds: Vec<RawFd> = self.clients.keys().copied().collect();
        for fd in fds {
            let (active, closing) = match self.clients.get(&fd) {
                Some(c) => (c.active_id, c.closing),
                None => continue,
            };
            if active != Some(sid) {
                if !closing {
                    if let Some(c) = self.clients.get_mut(&fd) {
                        c.outq.push_back(pack_msg(S_SESSIONS, &payload));
                    }
                    self.flush_client(fd);
                }
                continue;
            }
            let fallback = self.fallback_session(sid);
            match fallback {
                Some(fb) => {
                    let (rows, cols) = self
                        .clients
                        .get(&fd)
                        .map(|c| (c.rows, c.cols))
                        .unwrap_or((24, 80));
                    if let Some(c) = self.clients.get_mut(&fd) {
                        c.active_id = Some(fb);
                    }
                    self.last_active = Some(fb);
                    self.resize_session(fb, rows, cols);
                    let history_frame = self
                        .sessions
                        .get(&fb)
                        .map(|s| s.history.snapshot_frame(fb))
                        .unwrap_or_else(|| {
                            pack_msg(S_HISTORY, &history_payload(fb, &[]))
                        });
                    if let Some(c) = self.clients.get_mut(&fd) {
                        c.outq.push_back(pack_msg(S_SESSIONS, &payload));
                        c.outq.push_back(history_frame);
                    }
                    self.flush_client(fd);
                },
                None => {
                    if let Some(c) = self.clients.get_mut(&fd) {
                        c.active_id = None;
                        c.outq.push_back(pack_msg(S_SESSIONS, &empty_payload));
                        c.outq.push_back(pack_msg(S_EXIT, &[]));
                        c.closing = true;
                    }
                    self.flush_client(fd);
                },
            }
        }
    }

    fn write_session(&mut self, sid: u32, data: &[u8]) {
        let Some(sess) = self.sessions.get_mut(&sid) else { return };
        if sess.outbuf.is_empty() {
            let n = unsafe {
                libc::write(sess.master, data.as_ptr() as *const libc::c_void, data.len())
            };
            if n >= 0 {
                let written = n as usize;
                if written >= data.len() {
                    return;
                }
                sess.outbuf.extend_from_slice(&data[written..]);
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    sess.outbuf.extend_from_slice(data);
                } else {
                    return;
                }
            }
        } else {
            sess.outbuf.extend_from_slice(data);
        }
        if sess.outbuf.len() > 1024 * 1024 {
            let drop = sess.outbuf.len() - 1024 * 1024;
            sess.outbuf.drain(..drop);
        }
    }

    fn flush_session_write(&mut self, sid: u32) {
        let Some(sess) = self.sessions.get_mut(&sid) else { return };
        while !sess.outbuf.is_empty() {
            let n = unsafe {
                libc::write(
                    sess.master,
                    sess.outbuf.as_ptr() as *const libc::c_void,
                    sess.outbuf.len(),
                )
            };
            if n <= 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    return;
                }
                sess.outbuf.clear();
                return;
            }
            sess.outbuf.drain(..n as usize);
        }
    }

    fn broadcast_output(&mut self, sid: u32, data: &[u8]) {
        let fds: Vec<RawFd> = self
            .clients
            .iter()
            .filter(|(_, c)| c.active_id == Some(sid) && !c.closing)
            .map(|(fd, _)| *fd)
            .collect();
        if fds.is_empty() {
            return;
        }
        let mut frame = Vec::with_capacity(8 + 4 + data.len());
        frame.extend_from_slice(&S_OUTPUT.to_be_bytes());
        frame.extend_from_slice(&((4 + data.len()) as u32).to_be_bytes());
        frame.extend_from_slice(&sid.to_be_bytes());
        frame.extend_from_slice(data);
        if fds.len() == 1 {
            let fd = fds[0];
            if let Some(client) = self.clients.get_mut(&fd) {
                client.outq.push_back(frame);
            }
            self.flush_client(fd);
            return;
        }
        for fd in fds {
            if let Some(client) = self.clients.get_mut(&fd) {
                client.outq.push_back(frame.clone());
            }
            self.flush_client(fd);
        }
    }

    fn on_session_read(&mut self, sid: u32) {
        const MAX_CHUNKS: usize = 16;
        let mut buf = [0u8; 65536];
        for _ in 0..MAX_CHUNKS {
            let n = {
                let Some(sess) = self.sessions.get(&sid) else { return };
                unsafe {
                    libc::read(sess.master, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                }
            };
            if n > 0 {
                let data = &buf[..n as usize];
                if let Some(sess) = self.sessions.get_mut(&sid) {
                    sess.history.append(data);
                }
                self.broadcast_output(sid, data);
            } else if n == 0 {
                self.remove_session(sid, false);
                return;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                self.remove_session(sid, false);
                return;
            }
        }
    }

    fn reap_children(&mut self) {
        loop {
            let mut status: libc::c_int = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid <= 0 {
                break;
            }
            let found = self.sessions.values().find(|s| s.pid == pid).map(|s| s.id);
            if let Some(sid) = found {
                self.remove_session(sid, false);
            }
        }
    }

    fn on_client_read(&mut self, fd: RawFd) {
        let mut eof = false;
        loop {
            let res = {
                let Some(client) = self.clients.get_mut(&fd) else { return };
                let mut tmp = [0u8; 65536];
                client.sock.read(&mut tmp).map(|n| (n, tmp))
            };
            match res {
                Ok((0, _)) => {
                    eof = true;
                    break;
                },
                Ok((n, tmp)) => {
                    if let Some(client) = self.clients.get_mut(&fd) {
                        client.inbuf.extend_from_slice(&tmp[..n]);
                    }
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    eof = true;
                    break;
                },
            }
        }
        loop {
            let frame = {
                let Some(client) = self.clients.get(&fd) else { return };
                if client.inbuf.len() < 8 {
                    None
                } else {
                    let mtype = u32::from_be_bytes(client.inbuf[0..4].try_into().unwrap());
                    let mlen = u32::from_be_bytes(client.inbuf[4..8].try_into().unwrap()) as usize;
                    if mlen > MAX_FRAME {
                        Some((0, Vec::new(), usize::MAX))
                    } else if client.inbuf.len() < 8 + mlen {
                        None
                    } else {
                        let payload = client.inbuf[8..8 + mlen].to_vec();
                        Some((mtype, payload, 8 + mlen))
                    }
                }
            };
            let Some((mtype, payload, consume)) = frame else { break };
            if consume == usize::MAX {
                self.remove_client(fd);
                return;
            }
            if let Some(client) = self.clients.get_mut(&fd) {
                client.inbuf.drain(..consume);
            }
            self.on_client_frame(fd, mtype, &payload);
            if !self.clients.contains_key(&fd) {
                return;
            }
        }
        if eof && self.clients.contains_key(&fd) {
            self.remove_client(fd);
        }
    }

    fn on_client_frame(&mut self, fd: RawFd, mtype: u32, payload: &[u8]) {
        match mtype {
            C_ATTACH => {
                let (rows, cols, cwd) = if payload.len() >= 8 {
                    (
                        u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize,
                        u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize,
                        String::from_utf8_lossy(&payload[8..]).into_owned(),
                    )
                } else {
                    (24, 80, home_dir().to_string_lossy().into_owned())
                };
                if let Some(client) = self.clients.get_mut(&fd) {
                    client.rows = rows;
                    client.cols = cols;
                }
                if self.sessions.is_empty() {
                    let _ = self.create_session("", &cwd, rows.max(1), cols.max(2));
                }
                let sid = if let Some(last) = self.last_active {
                    if self.sessions.contains_key(&last) {
                        last
                    } else {
                        match self.order.first() {
                            Some(s) => *s,
                            None => return,
                        }
                    }
                } else {
                    match self.order.first() {
                        Some(s) => *s,
                        None => return,
                    }
                };
                self.activate(fd, sid, true);
            },
            C_SWITCH => {
                if payload.len() >= 4 {
                    let sid = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                    if self.sessions.contains_key(&sid) {
                        self.activate(fd, sid, false);
                    }
                }
            },
            C_INPUT => {
                if payload.len() >= 4 {
                    let sid = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                    let data = &payload[4..];
                    let active = self.clients.get(&fd).and_then(|c| c.active_id);
                    if active == Some(sid) && !data.is_empty() && self.sessions.contains_key(&sid) {
                        self.write_session(sid, data);
                    }
                }
            },
            C_RESIZE => {
                if payload.len() >= 8 {
                    let rows = u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
                    let cols = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
                    let active = self.clients.get(&fd).and_then(|c| c.active_id);
                    if let Some(client) = self.clients.get_mut(&fd) {
                        client.rows = rows;
                        client.cols = cols;
                    }
                    if let Some(sid) = active {
                        self.resize_session(sid, rows, cols);
                    }
                }
            },
            C_NEW => {
                let (name, cwd) = if payload.len() >= 2 {
                    let nlen =
                        u16::from_be_bytes(payload[0..2].try_into().unwrap()) as usize;
                    let end = (2 + nlen).min(payload.len());
                    let name = String::from_utf8_lossy(&payload[2..end]).into_owned();
                    let cwd = String::from_utf8_lossy(&payload[end..]).into_owned();
                    (name, cwd)
                } else {
                    (String::new(), home_dir().to_string_lossy().into_owned())
                };
                let (rows, cols, old_active) = self
                    .clients
                    .get(&fd)
                    .map(|c| (c.rows, c.cols, c.active_id))
                    .unwrap_or((24, 80, None));
                let mut cwd = cwd;
                if let Some(old_sid) = old_active {
                    if let Some(old) = self.sessions.get(&old_sid) {
                        if let Ok(path) = fs::read_link(format!("/proc/{}/cwd", old.pid)) {
                            if path.is_dir() {
                                cwd = path.to_string_lossy().into_owned();
                            }
                        }
                    }
                }
                if let Ok(sid) = self.create_session(&name, &cwd, rows.max(1), cols.max(2)) {
                    self.queue_sessions_all();
                    self.activate(fd, sid, false);
                }
            },
            C_CLOSE => {
                if payload.len() >= 4 {
                    let sid = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                    if self.sessions.contains_key(&sid) {
                        self.remove_session(sid, true);
                    }
                }
            },
            C_RENAME => {
                if payload.len() >= 4 {
                    let sid = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                    let new_name = String::from_utf8_lossy(&payload[4..]).into_owned();
                    if !new_name.trim().is_empty() && self.sessions.contains_key(&sid) {
                        let unique = self.unique_name(&new_name);
                        if let Some(sess) = self.sessions.get_mut(&sid) {
                            sess.name = unique;
                        }
                        self.queue_sessions_all();
                    }
                }
            },
            C_SHUTDOWN => {
                let sids: Vec<u32> = self.order.clone();
                for sid in sids {
                    self.remove_session(sid, true);
                }
                self.remove_client(fd);
            },
            C_DETACH => {
                self.remove_client(fd);
            },
            C_LIST => {
                let payload = self.sessions_payload();
                let proc_payload = self.session_info_payload(describe_process);
                let path_payload = self.session_info_payload(describe_path);
                if let Some(client) = self.clients.get_mut(&fd) {
                    client.outq.push_back(pack_msg(S_SESSIONS, &payload));
                    client.outq.push_back(pack_msg(S_PROCESS, &proc_payload));
                    client.outq.push_back(pack_msg(S_PATH, &path_payload));
                    client.closing = true;
                }
                self.flush_client(fd);
            },
            C_KILL_NAME => {
                let target = String::from_utf8_lossy(payload).trim().to_owned();
                let found = self
                    .order
                    .iter()
                    .filter_map(|sid| self.sessions.get(sid).map(|s| (*sid, s)))
                    .find(|(sid, s)| s.name == target || sid.to_string() == target)
                    .map(|(sid, s)| (sid, s.name.clone()));
                match found {
                    Some((sid, name)) => {
                        self.remove_session(sid, true);
                        self.queue_client(
                            fd,
                            S_TEXT,
                            format!("已删除会话: {name}\n").as_bytes(),
                        );
                    },
                    None => {
                        self.queue_client(
                            fd,
                            S_ERROR,
                            format!("会话不存在: {target}").as_bytes(),
                        );
                    },
                }
                if let Some(client) = self.clients.get_mut(&fd) {
                    client.closing = true;
                }
                self.flush_client(fd);
            },
            _ => {},
        }
    }

    fn accept_clients(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let fd = stream.as_raw_fd();
                    self.clients.insert(
                        fd,
                        DClient {
                            sock: stream,
                            inbuf: Vec::new(),
                            outq: VecDeque::new(),
                            out_off: 0,
                            active_id: None,
                            rows: 24,
                            cols: 80,
                            closing: false,
                        },
                    );
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    fn run(mut self) -> i32 {
        unsafe {
            libc::signal(libc::SIGCHLD, on_chld as *const () as libc::sighandler_t);
            libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
            libc::signal(libc::SIGHUP, on_stop as *const () as libc::sighandler_t);
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }

        loop {
            if STOP_FLAG.swap(false, Ordering::SeqCst) {
                break;
            }

            let mut pfds: Vec<libc::pollfd> = Vec::new();
            let mut sources: Vec<Source> = Vec::new();
            pfds.push(libc::pollfd {
                fd: self.listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            sources.push(Source::Listen);
            for (sid, sess) in &self.sessions {
                let mut events = libc::POLLIN;
                if !sess.outbuf.is_empty() {
                    events |= libc::POLLOUT;
                }
                pfds.push(libc::pollfd { fd: sess.master, events, revents: 0 });
                sources.push(Source::Session(*sid));
            }
            for (fd, client) in &self.clients {
                let mut events = libc::POLLIN;
                if !client.outq.is_empty() {
                    events |= libc::POLLOUT;
                }
                pfds.push(libc::pollfd { fd: *fd, events, revents: 0 });
                sources.push(Source::Client(*fd));
            }

            let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 100) };
            if r < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if r > 0 {
                for idx in 0..pfds.len() {
                    let revents = pfds[idx].revents;
                    if revents == 0 {
                        continue;
                    }
                    match sources[idx] {
                        Source::Listen => {
                            if revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0 {
                                self.accept_clients();
                            }
                        },
                        Source::Client(fd) => {
                            if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                                self.on_client_read(fd);
                            }
                            if self.clients.contains_key(&fd) && revents & libc::POLLOUT != 0 {
                                self.flush_client(fd);
                            }
                        },
                        Source::Session(sid) => {
                            if revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                                self.on_session_read(sid);
                            }
                            if self.sessions.contains_key(&sid) && revents & libc::POLLOUT != 0 {
                                self.flush_session_write(sid);
                            }
                        },
                    }
                }
            }
            if SIGCHLD_FLAG.swap(false, Ordering::SeqCst) {
                self.reap_children();
            }
            if self.sessions.is_empty() && self.clients.is_empty() {
                break;
            }
        }
        0
    }
}

pub fn run_daemon() -> i32 {
    let _ = fs::create_dir_all(cache_dir());
    let _ = fs::create_dir_all(runtime_dir());
    let lock_path = lock_path();
    let lock_file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(_) => return 0,
    };
    let flock_res = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if flock_res != 0 {
        return 0;
    }

    let sock = sock_path();
    let _ = fs::remove_file(&sock);
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            log_daemon(&format!("bind failed: {e}"));
            return 1;
        },
    };
    let _ = fs::set_permissions(&sock, fs::Permissions::from_mode(0o600));
    if let Err(e) = listener.set_nonblocking(true) {
        log_daemon(&format!("set_nonblocking failed: {e}"));
        return 1;
    }

    let daemon = Daemon {
        listener,
        sessions: HashMap::new(),
        order: Vec::new(),
        clients: HashMap::new(),
        next_id: 1,
        last_active: None,
        _lock_file: lock_file,
    };
    let code = daemon.run();
    let _ = fs::remove_file(&sock);
    code
}
