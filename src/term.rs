use unicode_width::UnicodeWidthChar;

use crate::SessionInfo;

#[derive(Debug, Clone)]
pub enum Color {
    Idx(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone)]
pub struct SGRState {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    blink: bool,
    reverse: bool,
    conceal: bool,
    strike: bool,
    fg: Option<Color>,
    bg: Option<Color>,
}

impl Default for SGRState {
    fn default() -> Self {
        Self::new()
    }
}

impl SGRState {
    pub fn new() -> Self {
        Self {
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            blink: false,
            reverse: false,
            conceal: false,
            strike: false,
            fg: None,
            bg: None,
        }
    }

    pub fn reset(&mut self) {
        self.bold = false;
        self.dim = false;
        self.italic = false;
        self.underline = false;
        self.blink = false;
        self.reverse = false;
        self.conceal = false;
        self.strike = false;
        self.fg = None;
        self.bg = None;
    }

    fn parse_params(raw: &str) -> Option<Vec<i32>> {
        if raw.is_empty() {
            return Some(vec![0]);
        }
        let mut out = Vec::new();
        for part in raw.split(';') {
            if part.contains(':') {
                let sub: Vec<&str> = part.split(':').collect();
                let head: i32 = if sub[0].is_empty() { 0 } else { sub[0].parse().ok()? };
                if (head == 38 || head == 48) && sub.len() >= 3 {
                    if sub[1] == "5" {
                        let idx: i32 = if sub[2].is_empty() { 0 } else { sub[2].parse().ok()? };
                        out.extend_from_slice(&[head, 5, idx]);
                        continue;
                    }
                    let mut vals: Vec<i32> = Vec::new();
                    for x in &sub[2..] {
                        vals.push(if x.is_empty() { 0 } else { x.parse().ok()? });
                    }
                    while vals.len() > 3 {
                        vals.remove(0);
                    }
                    while vals.len() < 3 {
                        vals.push(0);
                    }
                    out.push(head);
                    out.push(2);
                    out.extend_from_slice(&vals);
                    continue;
                }
                out.push(head);
                continue;
            }
            if part.is_empty() {
                out.push(0);
            } else {
                out.push(part.parse().ok()?);
            }
        }
        Some(out)
    }

    pub fn apply(&mut self, raw: &str) {
        let Some(params) = Self::parse_params(raw) else { return };
        let mut i = 0usize;
        while i < params.len() {
            let p = params[i];
            match p {
                0 => self.reset(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                5 => self.blink = true,
                7 => self.reverse = true,
                8 => self.conceal = true,
                9 => self.strike = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                },
                23 => self.italic = false,
                24 => self.underline = false,
                25 => self.blink = false,
                27 => self.reverse = false,
                28 => self.conceal = false,
                29 => self.strike = false,
                30..=37 => self.fg = Some(Color::Idx((p - 30) as u8)),
                38 => {
                    if i + 2 < params.len() && params[i + 1] == 5 {
                        self.fg = Some(Color::Idx((params[i + 2] & 0xFF) as u8));
                        i += 2;
                    } else if i + 4 < params.len() && params[i + 1] == 2 {
                        self.fg = Some(Color::Rgb(
                            (params[i + 2] & 0xFF) as u8,
                            (params[i + 3] & 0xFF) as u8,
                            (params[i + 4] & 0xFF) as u8,
                        ));
                        i += 4;
                    }
                },
                39 => self.fg = None,
                40..=47 => self.bg = Some(Color::Idx((p - 40) as u8)),
                48 => {
                    if i + 2 < params.len() && params[i + 1] == 5 {
                        self.bg = Some(Color::Idx((params[i + 2] & 0xFF) as u8));
                        i += 2;
                    } else if i + 4 < params.len() && params[i + 1] == 2 {
                        self.bg = Some(Color::Rgb(
                            (params[i + 2] & 0xFF) as u8,
                            (params[i + 3] & 0xFF) as u8,
                            (params[i + 4] & 0xFF) as u8,
                        ));
                        i += 4;
                    }
                },
                49 => self.bg = None,
                90..=97 => self.fg = Some(Color::Idx((p - 90 + 8) as u8)),
                100..=107 => self.bg = Some(Color::Idx((p - 100 + 8) as u8)),
                _ => {},
            }
            i += 1;
        }
    }

    fn color_sgr(color: &Option<Color>, fg: bool) -> String {
        match color {
            None => {
                if fg {
                    "39".to_owned()
                } else {
                    "49".to_owned()
                }
            },
            Some(Color::Idx(n)) => {
                format!("{};5;{}", if fg { "38" } else { "48" }, n)
            },
            Some(Color::Rgb(r, g, b)) => {
                format!("{};2;{};{};{}", if fg { "38" } else { "48" }, r, g, b)
            },
        }
    }

    pub fn restore(&self) -> Vec<u8> {
        let mut parts = vec!["0".to_owned()];
        if self.bold {
            parts.push("1".to_owned());
        }
        if self.dim {
            parts.push("2".to_owned());
        }
        if self.italic {
            parts.push("3".to_owned());
        }
        if self.underline {
            parts.push("4".to_owned());
        }
        if self.blink {
            parts.push("5".to_owned());
        }
        if self.reverse {
            parts.push("7".to_owned());
        }
        if self.conceal {
            parts.push("8".to_owned());
        }
        if self.strike {
            parts.push("9".to_owned());
        }
        parts.push(Self::color_sgr(&self.fg, true));
        parts.push(Self::color_sgr(&self.bg, false));
        format!("\x1b[{}m", parts.join(";")).into_bytes()
    }
}

pub struct OutputParser {
    pub pending: Vec<u8>,
    pub alt_screen: bool,
}

impl Default for OutputParser {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputParser {
    pub fn new() -> Self {
        Self { pending: Vec::new(), alt_screen: false }
    }

    pub fn flush_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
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

    fn csi(
        &mut self,
        seq: &[u8],
        body: &[u8],
        fin: char,
        replay: bool,
        rows: usize,
        sgr: &mut SGRState,
    ) -> Option<Vec<u8>> {
        let raw: String = body.iter().map(|&b| b as char).collect();
        if matches!(fin, 'h' | 'l') && raw.starts_with('?') {
            if raw[1..].split(';').any(|p| matches!(p, "1049" | "1047" | "47")) {
                self.alt_screen = fin == 'h';
            }
        }
        if fin == 'm' && !raw.chars().any(|ch| "?><=!".contains(ch)) {
            sgr.apply(&raw);
            return Some(seq.to_vec());
        }
        if fin == 'r' && !raw.chars().any(|ch| "?><=!$".contains(ch)) {
            let parts: Vec<&str> = raw.split(';').collect();
            let top: i32 = parts.first().and_then(|p| if p.is_empty() { Some(0) } else { p.parse().ok() }).unwrap_or(0);
            let bottom: i32 = parts
                .get(1)
                .and_then(|p| if p.is_empty() { Some(0) } else { p.parse().ok() })
                .unwrap_or(0);
            let mut top = if top <= 0 { 1 } else { top };
            let mut bottom = if bottom <= 0 || bottom > rows as i32 { rows as i32 } else { bottom };
            if top < 1 {
                top = 1;
            }
            if bottom > rows as i32 {
                bottom = rows as i32;
            }
            if top >= bottom {
                return Some(Vec::new());
            }
            return Some(format!("\x1b[{top};{bottom}r").into_bytes());
        }
        if replay {
            if matches!(fin, 'n' | 'c' | 't' | 'u' | 'x') {
                return Some(Vec::new());
            }
            if fin == 'p' && raw.contains('$') {
                return Some(Vec::new());
            }
        }
        Some(seq.to_vec())
    }

    pub fn feed(&mut self, data: &[u8], replay: bool, rows: usize, sgr: &mut SGRState) -> Vec<u8> {
        if data.is_empty() && self.pending.is_empty() {
            return Vec::new();
        }
        let mut buf = std::mem::take(&mut self.pending);
        buf.extend_from_slice(data);
        let mut out = Vec::with_capacity(buf.len());
        let n = buf.len();
        let mut i = 0usize;

        while i < n {
            let j = match buf[i..].iter().position(|&b| b == 0x1b) {
                Some(off) => i + off,
                None => {
                    out.extend_from_slice(&buf[i..]);
                    break;
                },
            };
            if j > i {
                out.extend_from_slice(&buf[i..j]);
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
                    let seq = &buf[i..=k];
                    let body = &buf[i + 2..k];
                    let fin = buf[k] as char;
                    if let Some(processed) = self.csi(seq, body, fin, replay, rows, sgr) {
                        out.extend_from_slice(&processed);
                    }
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
                    let st = buf[start..].windows(2).position(|w| w == b"\x1b\\").map(|o| start + o);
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
                        if c == 0x50 && Self::dcs_query(payload) {
                            keep = false;
                        } else if c == 0x5f && Self::apc_query(payload) {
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
                    sgr.reset();
                    out.extend_from_slice(&buf[i..i + 2]);
                    out.extend_from_slice(format!("\x1b[1;{}r", rows.max(1)).as_bytes());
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
                    i += 2;
                },
            }
        }
        out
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

#[derive(Debug, Clone)]
pub struct InputMode {
    pub chars: String,
    pub original: String,
    pub pending_utf8: Vec<u8>,
}

pub struct BarRenderer;

impl BarRenderer {
    const BAR_BG: &'static [u8] = b"\x1b[48;2;46;52;64m";
    const ACTIVE: &'static [u8] = b"\x1b[1;38;2;46;52;64;48;2;136;192;208m";
    const INACTIVE: &'static [u8] = b"\x1b[22;38;2;129;161;193;48;2;46;52;64m";
    const PROMPT: &'static [u8] = b"\x1b[1;38;2;216;222;233;48;2;46;52;64m";

    pub fn render(
        rows: usize,
        cols: usize,
        sessions: &[SessionInfo],
        active_id: Option<u32>,
        input_mode: Option<&InputMode>,
        cursor: (usize, usize),
        sgr: &SGRState,
    ) -> Vec<u8> {
        let (mut cur_r, mut cur_c) = cursor;
        cur_r = cur_r.min(rows.saturating_sub(3));
        cur_c = cur_c.min(cols.saturating_sub(1));

        let mut out = Vec::new();
        out.extend_from_slice(b"\x1b[0m\x1b[49m");
        if rows > 2 {
            out.extend_from_slice(format!("\x1b[{};1H\x1b[K", rows - 1).as_bytes());
        }
        out.extend_from_slice(format!("\x1b[{rows};1H").as_bytes());
        out.extend_from_slice(Self::BAR_BG);

        if let Some(mode) = input_mode {
            let prefix = format!(" 重命名 {}: ", mode.original);
            let text = format!("{prefix}{}", mode.chars);
            let visible = fit_suffix(&text, cols.saturating_sub(1).max(1));
            out.extend_from_slice(Self::PROMPT);
            out.extend_from_slice(visible.as_bytes());
            out.extend_from_slice(b"\x1b[7m \x1b[27m");
            out.extend_from_slice(Self::BAR_BG);
            out.extend_from_slice(b"\x1b[K");
        } else {
            if !sessions.is_empty() {
                let mut items: Vec<(String, bool, usize)> = sessions
                    .iter()
                    .map(|s| {
                        let text = format!(" {} ", s.name);
                        let w = str_width(&text);
                        (text, Some(s.id) == active_id, w)
                    })
                    .collect();
                let mut active_idx = 0usize;
                for (idx, s) in sessions.iter().enumerate() {
                    if Some(s.id) == active_id {
                        active_idx = idx;
                        break;
                    }
                }
                let total: usize = items.iter().map(|i| i.2).sum();
                let (lo, hi) = if total <= cols {
                    (0usize, items.len())
                } else {
                    let mut lo = active_idx;
                    let mut hi = active_idx + 1;
                    if items[active_idx].2 > cols {
                        let avail = cols.saturating_sub(2).max(1);
                        let name = truncate_to_width(&sessions[active_idx].name, avail);
                        let text = format!(" {name} ");
                        let w = cols.min(str_width(&text));
                        items[active_idx] = (text, true, w);
                    }
                    let mut used = items[active_idx].2;
                    let mut left: isize = active_idx as isize - 1;
                    let mut right = active_idx + 1;
                    loop {
                        let mut progressed = false;
                        if left >= 0 {
                            let l = left as usize;
                            if used + items[l].2 <= cols {
                                used += items[l].2;
                                lo = l;
                                left -= 1;
                                progressed = true;
                            }
                        }
                        if right < items.len() && used + items[right].2 <= cols {
                            used += items[right].2;
                            hi = right + 1;
                            right += 1;
                            progressed = true;
                        }
                        if !progressed {
                            break;
                        }
                    }
                    (lo, hi)
                };
                for (text, is_active, _) in &items[lo..hi] {
                    out.extend_from_slice(if *is_active {
                        Self::ACTIVE
                    } else {
                        Self::INACTIVE
                    });
                    out.extend_from_slice(text.as_bytes());
                }
            }
            out.extend_from_slice(Self::BAR_BG);
            out.extend_from_slice(b"\x1b[K");
        }

        out.extend_from_slice(&sgr.restore());
        out.extend_from_slice(format!("\x1b[{};{}H", cur_r + 1, cur_c + 1).as_bytes());
        out
    }
}
