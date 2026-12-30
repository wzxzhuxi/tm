use std::borrow::Cow;

use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy)]
struct SavedCursor {
    row: usize,
    col: usize,
    wrap: bool,
    autowrap: bool,
    origin: bool,
}

struct CursorTracker {
    rows: usize,
    cols: usize,
    row: usize,
    col: usize,
    wrap: bool,
    autowrap: bool,
    origin: bool,
    scroll_top: usize,
    scroll_bottom: usize,
    saved: SavedCursor,
    alt: bool,
    alt_saved: SavedCursor,
    pending_utf8: Vec<u8>,
}

impl CursorTracker {
    fn new(rows: usize, cols: usize) -> Self {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let default_saved = SavedCursor {
            row: 0,
            col: 0,
            wrap: false,
            autowrap: true,
            origin: false,
        };
        Self {
            rows,
            cols,
            row: 0,
            col: 0,
            wrap: false,
            autowrap: true,
            origin: false,
            scroll_top: 0,
            scroll_bottom: rows - 1,
            saved: default_saved,
            alt: false,
            alt_saved: default_saved,
            pending_utf8: Vec::new(),
        }
    }

    fn snapshot(&self) -> SavedCursor {
        SavedCursor {
            row: self.row,
            col: self.col,
            wrap: self.wrap,
            autowrap: self.autowrap,
            origin: self.origin,
        }
    }

    fn restore(&mut self, s: SavedCursor) {
        self.row = s.row.min(self.rows - 1);
        self.col = s.col.min(self.cols - 1);
        self.wrap = s.wrap;
        self.autowrap = s.autowrap;
        self.origin = s.origin;
    }

    fn reset(&mut self, rows: usize) {
        self.rows = rows.max(1);
        self.row = 0;
        self.col = 0;
        self.wrap = false;
        self.autowrap = true;
        self.origin = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.saved =
            SavedCursor { row: 0, col: 0, wrap: false, autowrap: true, origin: false };
        self.alt = false;
        self.pending_utf8.clear();
    }

    fn resize(&mut self, rows: usize, cols: usize) -> (usize, usize) {
        self.rows = rows.max(1);
        self.cols = cols.max(1);
        self.row = self.row.min(self.rows - 1);
        self.col = self.col.min(self.cols - 1);
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.wrap = false;
        self.pending_utf8.clear();
        (self.row, self.col)
    }

    fn cursor(&self) -> (usize, usize) {
        (self.row.min(self.rows - 1), self.col.min(self.cols - 1))
    }

    fn set_region(&mut self, top: usize, bottom: usize) {
        self.scroll_top = top.min(self.rows - 1);
        self.scroll_bottom = bottom.clamp(self.scroll_top, self.rows - 1);
        self.wrap = false;
        self.row = if self.origin { self.scroll_top } else { 0 };
        self.col = 0;
    }

    fn linefeed(&mut self) {
        if self.row != self.scroll_bottom && self.row + 1 < self.rows {
            self.row += 1;
        }
        self.wrap = false;
    }

    fn reverse_index(&mut self) {
        if self.row != self.scroll_top && self.row > 0 {
            self.row -= 1;
        }
        self.wrap = false;
    }

    fn put_char(&mut self, width: usize) {
        if width == 0 || width > self.cols {
            return;
        }
        if self.wrap {
            if self.autowrap {
                self.col = 0;
                self.linefeed();
            } else {
                self.wrap = false;
                self.col = self.cols - 1;
            }
        }
        if self.col + width > self.cols {
            if self.autowrap {
                self.col = 0;
                self.linefeed();
            } else {
                self.col = self.cols - width;
            }
        }
        if self.col + width >= self.cols {
            self.col = self.cols - 1;
            self.wrap = self.autowrap;
        } else {
            self.col += width;
        }
    }

    fn put_ascii_run(&mut self, mut n: usize) {
        while n > 0 {
            if self.wrap {
                if self.autowrap {
                    self.col = 0;
                    self.linefeed();
                } else {
                    self.wrap = false;
                    self.col = self.cols - 1;
                }
            }
            let space = self.cols - self.col;
            if n < space {
                self.col += n;
                return;
            }
            n -= space;
            if !self.autowrap {
                self.col = self.cols - 1;
                self.wrap = false;
                return;
            }
            self.col = self.cols - 1;
            self.wrap = true;
            if n == 0 {
                return;
            }
        }
    }

    fn text(&mut self, data: &[u8]) {
        let mut i = 0usize;

        if !self.pending_utf8.is_empty() {
            let mut pending = std::mem::take(&mut self.pending_utf8);
            while !pending.is_empty() && i < data.len() {
                pending.push(data[i]);
                i += 1;
                match std::str::from_utf8(&pending) {
                    Ok(s) => {
                        for ch in s.chars() {
                            self.put_char(char_width(ch));
                        }
                        pending.clear();
                    },
                    Err(e) => {
                        let valid = e.valid_up_to();
                        if valid > 0 {
                            let s = unsafe { std::str::from_utf8_unchecked(&pending[..valid]) };
                            for ch in s.chars() {
                                self.put_char(char_width(ch));
                            }
                            pending.drain(..valid);
                        }
                        if e.error_len().is_some() {
                            pending.clear();
                        }
                    },
                }
            }
            self.pending_utf8 = pending;
        }

        let n = data.len();
        while i < n {
            let b = data[i];
            if b < 0x20 {
                i += 1;
                match b {
                    0x08 => {
                        self.wrap = false;
                        if self.col > 0 {
                            self.col -= 1;
                        }
                    },
                    0x09 => {
                        self.wrap = false;
                        let next = (self.col / 8 + 1) * 8;
                        self.col = next.min(self.cols - 1);
                    },
                    0x0a..=0x0c => self.linefeed(),
                    0x0d => {
                        self.col = 0;
                        self.wrap = false;
                    },
                    _ => {},
                }
            } else if b < 0x7f {
                let start = i;
                while i < n && (0x20..0x7f).contains(&data[i]) {
                    i += 1;
                }
                self.put_ascii_run(i - start);
            } else if b == 0x7f {
                i += 1;
            } else {
                let start = i;
                let needed = if b & 0xE0 == 0xC0 {
                    2
                } else if b & 0xF0 == 0xE0 {
                    3
                } else if b & 0xF8 == 0xF0 {
                    4
                } else {
                    1
                };
                if needed == 1 {
                    i += 1;
                    continue;
                }
                if start + needed > n {
                    self.pending_utf8.extend_from_slice(&data[start..]);
                    break;
                }
                match std::str::from_utf8(&data[start..start + needed]) {
                    Ok(s) => {
                        for ch in s.chars() {
                            self.put_char(char_width(ch));
                        }
                        i = start + needed;
                    },
                    Err(_) => {
                        i += 1;
                    },
                }
            }
        }
    }

    fn esc(&mut self, c: u8) {
        match c {
            b'7' => self.saved = self.snapshot(),
            b'8' => {
                let s = self.saved;
                self.restore(s);
            },
            b'D' => self.linefeed(),
            b'E' => {
                self.col = 0;
                self.linefeed();
            },
            b'M' => self.reverse_index(),
            _ => {},
        }
    }

    fn csi(&mut self, body: &[u8], fin: char) {
        if body.first() == Some(&b'?') {
            if matches!(fin, 'h' | 'l') {
                if has_param(body, 6) {
                    self.origin = fin == 'h';
                }
                if has_param(body, 7) {
                    self.autowrap = fin == 'h';
                }
                if has_param(body, 1049) || has_param(body, 1047) || has_param(body, 47) {
                    if fin == 'h' {
                        if !self.alt {
                            self.alt_saved = self.snapshot();
                            self.alt = true;
                        }
                    } else if self.alt {
                        self.alt = false;
                        let s = self.alt_saved;
                        self.restore(s);
                    }
                }
            }
            return;
        }
        if body.first().is_some_and(|b| matches!(b, b'>' | b'<' | b'=' | b'!')) {
            return;
        }
        let rows = self.rows;
        let cols = self.cols;
        match fin {
            'A' => {
                let n = param(body, 0, 1).max(1);
                let min_row = if self.row >= self.scroll_top { self.scroll_top } else { 0 };
                self.row = self.row.saturating_sub(n).max(min_row);
                self.wrap = false;
            },
            'B' => {
                let n = param(body, 0, 1).max(1);
                let max_row =
                    if self.row <= self.scroll_bottom { self.scroll_bottom } else { rows - 1 };
                self.row = (self.row + n).min(max_row);
                self.wrap = false;
            },
            'C' => {
                let n = param(body, 0, 1).max(1);
                self.col = (self.col + n).min(cols - 1);
                self.wrap = false;
            },
            'D' => {
                let n = param(body, 0, 1).max(1);
                self.col = self.col.saturating_sub(n);
                self.wrap = false;
            },
            'E' => {
                let n = param(body, 0, 1).max(1);
                let max_row =
                    if self.row <= self.scroll_bottom { self.scroll_bottom } else { rows - 1 };
                self.row = (self.row + n).min(max_row);
                self.col = 0;
                self.wrap = false;
            },
            'F' => {
                let n = param(body, 0, 1).max(1);
                let min_row = if self.row >= self.scroll_top { self.scroll_top } else { 0 };
                self.row = self.row.saturating_sub(n).max(min_row);
                self.col = 0;
                self.wrap = false;
            },
            'G' | '`' => {
                let n = param(body, 0, 1).max(1);
                self.col = (n - 1).min(cols - 1);
                self.wrap = false;
            },
            'H' | 'f' => {
                let r = param(body, 0, 1).max(1) - 1;
                let c = param(body, 1, 1).max(1) - 1;
                self.row = if self.origin {
                    (self.scroll_top + r).min(self.scroll_bottom)
                } else {
                    r.min(rows - 1)
                };
                self.col = c.min(cols - 1);
                self.wrap = false;
            },
            'd' => {
                let r = param(body, 0, 1).max(1) - 1;
                self.row = if self.origin {
                    (self.scroll_top + r).min(self.scroll_bottom)
                } else {
                    r.min(rows - 1)
                };
                self.wrap = false;
            },
            'a' => {
                let n = param(body, 0, 1).max(1);
                self.col = (self.col + n).min(cols - 1);
                self.wrap = false;
            },
            'e' => {
                let n = param(body, 0, 1).max(1);
                self.row = (self.row + n).min(rows - 1);
                self.wrap = false;
            },
            's' if body.is_empty() => {
                self.saved = self.snapshot();
            },
            'u' if body.is_empty() => {
                let s = self.saved;
                self.restore(s);
            },
            _ => {},
        }
    }
}

fn param(body: &[u8], idx: usize, default: usize) -> usize {
    let mut n = 0usize;
    let mut cur = 0usize;
    let mut seen = false;
    for &b in body {
        if b == b';' {
            if n == idx {
                return if seen { cur } else { default };
            }
            n += 1;
            cur = 0;
            seen = false;
        } else if b.is_ascii_digit() {
            cur = cur.saturating_mul(10).saturating_add((b - b'0') as usize);
            seen = true;
        }
    }
    if n == idx && seen {
        cur
    } else {
        default
    }
}

fn has_param(body: &[u8], val: usize) -> bool {
    let mut cur = 0usize;
    let mut seen = false;
    for &b in body {
        if b == b';' {
            if seen && cur == val {
                return true;
            }
            cur = 0;
            seen = false;
        } else if b.is_ascii_digit() {
            cur = cur.saturating_mul(10).saturating_add((b - b'0') as usize);
            seen = true;
        }
    }
    seen && cur == val
}

fn push_usize(out: &mut Vec<u8>, mut v: usize) {
    if v == 0 {
        out.push(b'0');
        return;
    }
    let mut tmp = [0u8; 20];
    let mut idx = tmp.len();
    while v > 0 {
        idx -= 1;
        tmp[idx] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    out.extend_from_slice(&tmp[idx..]);
}

pub struct OutputParser {
    pub pending: Vec<u8>,
    pub alt_screen: bool,
    cursor: CursorTracker,
}

impl OutputParser {
    pub fn new(rows: usize, cols: usize) -> Self {
        Self { pending: Vec::new(), alt_screen: false, cursor: CursorTracker::new(rows, cols) }
    }

    pub fn flush_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    pub fn cursor(&self) -> (usize, usize) {
        self.cursor.cursor()
    }

    pub fn resize(&mut self, rows: usize, cols: usize) -> (usize, usize) {
        self.cursor.resize(rows, cols)
    }

    fn osc_query(payload: &[u8]) -> bool {
        let mut parts = payload.splitn(2, |&b| b == b';');
        let cmd = parts.next().unwrap_or(&[]);
        let rest = parts.next().unwrap_or(&[]);
        if matches!(cmd, b"10" | b"11" | b"12" | b"4") {
            rest.contains(&b'?')
        } else if cmd == b"52" {
            rest.starts_with(b"?")
        } else {
            false
        }
    }

    fn apc_query(payload: &[u8]) -> bool {
        if !payload.starts_with(b"G") {
            return false;
        }
        let header = payload[1..].splitn(2, |&b| b == b';').next().unwrap_or(&[]);
        header.split(|&b| b == b',').any(|p| p == b"a=q")
    }

    fn dcs_query(payload: &[u8]) -> bool {
        payload.starts_with(b"$q") || payload.starts_with(b"+q")
    }

    fn quiet_kitty(payload: &[u8]) -> Vec<u8> {
        let rest = &payload[1..];
        let (header, tail) = match rest.iter().position(|&b| b == b';') {
            Some(pos) => (&rest[..pos], Some(&rest[pos + 1..])),
            None => (rest, None),
        };
        let mut parts: Vec<Vec<u8>> = if header.is_empty() {
            Vec::new()
        } else {
            header.split(|&b| b == b',').map(|p| p.to_vec()).collect()
        };
        let mut found = false;
        for p in &mut parts {
            if p.starts_with(b"q=") {
                *p = b"q=2".to_vec();
                found = true;
            }
        }
        if !found {
            parts.push(b"q=2".to_vec());
        }
        let joined = parts.join(&b',');
        let mut out = Vec::with_capacity(payload.len() + 8);
        out.extend_from_slice(b"\x1b_G");
        out.extend_from_slice(&joined);
        if let Some(tail) = tail {
            out.push(b';');
            out.extend_from_slice(tail);
        }
        out.extend_from_slice(b"\x1b\\");
        out
    }

    fn csi_seq(&mut self, seq: &[u8], body: &[u8], fin: char, replay: bool, out: &mut Vec<u8>) {
        if matches!(fin, 'h' | 'l')
            && body.starts_with(b"?")
            && (has_param(body, 1049) || has_param(body, 1047) || has_param(body, 47))
        {
            self.alt_screen = fin == 'h';
        }
        if fin == 'r' && !body.iter().any(|&b| matches!(b, b'?' | b'>' | b'<' | b'=' | b'!' | b'$'))
        {
            let rows = self.cursor.rows as i32;
            let top = param(body, 0, 0) as i32;
            let bottom = param(body, 1, 0) as i32;
            let top = if top <= 0 { 1 } else { top.min(rows) };
            let bottom = if bottom <= 0 || bottom > rows { rows } else { bottom };
            if top >= bottom {
                return;
            }
            out.extend_from_slice(b"\x1b[");
            push_usize(out, top as usize);
            out.push(b';');
            push_usize(out, bottom as usize);
            out.push(b'r');
            self.cursor.set_region(top as usize - 1, bottom as usize - 1);
            return;
        }
        if replay {
            if matches!(fin, 'n' | 'c' | 't' | 'u' | 'x') {
                return;
            }
            if fin == 'p' && body.contains(&b'$') {
                return;
            }
        }
        out.extend_from_slice(seq);
        self.cursor.csi(body, fin);
    }

    fn scan(&mut self, buf: &[u8], replay: bool, out: &mut Vec<u8>) {
        let n = buf.len();
        let mut i = 0usize;
        while i < n {
            let j = match buf[i..].iter().position(|&b| b == 0x1b) {
                Some(off) => i + off,
                None => {
                    let span = &buf[i..];
                    out.extend_from_slice(span);
                    self.cursor.text(span);
                    break;
                },
            };
            if j > i {
                let span = &buf[i..j];
                out.extend_from_slice(span);
                self.cursor.text(span);
            }
            i = j;
            if i + 1 >= n {
                self.pending = buf[i..].to_vec();
                break;
            }
            let c = buf[i + 1];
            match c {
                0x5b => {
                    let mut k = i + 2;
                    while k < n && !(0x40..=0x7e).contains(&buf[k]) {
                        k += 1;
                    }
                    if k >= n {
                        if n - i > 8192 {
                            out.extend_from_slice(&buf[i..]);
                            break;
                        }
                        self.pending = buf[i..].to_vec();
                        break;
                    }
                    let body = &buf[i + 2..k];
                    let fin = buf[k] as char;
                    self.csi_seq(&buf[i..=k], body, fin, replay, out);
                    i = k + 1;
                },
                0x5d => {
                    let start = i + 2;
                    let bel = buf[start..].iter().position(|&b| b == 0x07).map(|o| start + o);
                    let st = buf[start..]
                        .windows(2)
                        .position(|w| w == b"\x1b\\")
                        .map(|o| start + o);
                    if bel.is_none() && st.is_none() {
                        if n - i > 65536 {
                            out.extend_from_slice(&buf[i..]);
                            break;
                        }
                        self.pending = buf[i..].to_vec();
                        break;
                    }
                    let (end, payload_end) = match (bel, st) {
                        (Some(b), Some(s)) if b < s => (b + 1, b),
                        (Some(b), None) => (b + 1, b),
                        (_, Some(s)) => (s + 2, s),
                        _ => unreachable!(),
                    };
                    let payload = &buf[start..payload_end];
                    if !(replay && Self::osc_query(payload)) {
                        out.extend_from_slice(&buf[i..end]);
                    }
                    i = end;
                },
                0x50 | 0x5f | 0x5e | 0x58 => {
                    let start = i + 2;
                    let st = buf[start..]
                        .windows(2)
                        .position(|w| w == b"\x1b\\")
                        .map(|o| start + o);
                    let Some(st) = st else {
                        if n - i > 4 * 1024 * 1024 {
                            out.extend_from_slice(&buf[i..]);
                            break;
                        }
                        self.pending = buf[i..].to_vec();
                        break;
                    };
                    let end = st + 2;
                    let payload = &buf[start..st];
                    let mut keep = true;
                    if replay {
                        if (c == 0x50 && Self::dcs_query(payload))
                            || (c == 0x5f && Self::apc_query(payload))
                        {
                            keep = false;
                        } else if c == 0x5f && payload.starts_with(b"G") {
                            out.extend_from_slice(&Self::quiet_kitty(payload));
                            i = end;
                            continue;
                        }
                    }
                    if keep {
                        out.extend_from_slice(&buf[i..end]);
                    }
                    i = end;
                },
                0x28 | 0x29 | 0x2a | 0x2b | 0x2d | 0x2e | 0x2f | 0x23 => {
                    if i + 2 >= n {
                        self.pending = buf[i..].to_vec();
                        break;
                    }
                    out.extend_from_slice(&buf[i..i + 3]);
                    i += 3;
                },
                0x63 => {
                    self.alt_screen = false;
                    self.cursor.reset(self.cursor.rows);
                    out.extend_from_slice(&buf[i..i + 2]);
                    out.extend_from_slice(b"\x1b[1;");
                    push_usize(out, self.cursor.rows);
                    out.push(b'r');
                    i += 2;
                },
                0x5a => {
                    if !replay {
                        out.extend_from_slice(&buf[i..i + 2]);
                    }
                    i += 2;
                },
                0x20 | 0x21 | 0x22 | 0x24 | 0x25 | 0x26 | 0x27 | 0x2c => {
                    if i + 2 >= n {
                        self.pending = buf[i..].to_vec();
                        break;
                    }
                    out.extend_from_slice(&buf[i..i + 3]);
                    i += 3;
                },
                _ => {
                    out.extend_from_slice(&buf[i..i + 2]);
                    self.cursor.esc(c);
                    i += 2;
                },
            }
        }
    }

    pub fn feed<'a>(&mut self, data: &'a [u8], replay: bool) -> Cow<'a, [u8]> {
        if data.is_empty() && self.pending.is_empty() {
            return Cow::Borrowed(data);
        }
        if self.pending.is_empty() {
            if !data.contains(&0x1b) {
                self.cursor.text(data);
                return Cow::Borrowed(data);
            }
            let mut out = Vec::with_capacity(data.len());
            self.scan(data, replay, &mut out);
            return Cow::Owned(out);
        }
        let mut buf = std::mem::take(&mut self.pending);
        buf.extend_from_slice(data);
        let mut out = Vec::with_capacity(buf.len());
        self.scan(&buf, replay, &mut out);
        Cow::Owned(out)
    }
}

pub fn char_width(c: char) -> usize {
    c.width().unwrap_or(0)
}

pub fn str_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

pub fn truncate_to_width(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if str_width(s) <= width {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let limit = width.saturating_sub(1);
    for ch in s.chars() {
        let w = char_width(ch);
        if used + w > limit {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

pub fn fit_suffix(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if str_width(s) <= width {
        return s.to_owned();
    }
    let mut chars: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in s.chars().rev() {
        let w = char_width(ch);
        if used + w > width {
            break;
        }
        chars.push(ch);
        used += w;
    }
    chars.reverse();
    chars.into_iter().collect()
}
