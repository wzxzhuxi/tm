use std::ffi::c_void;
use std::os::raw::{c_char, c_int};
use std::sync::Once;

#[repr(C)]
#[derive(Debug, Copy, Clone, Default)]
pub struct VTermPos {
    pub row: c_int,
    pub col: c_int,
}

#[link(name = "vterm")]
extern "C" {
    fn vterm_check_version(major: c_int, minor: c_int) -> c_int;
    fn vterm_new(rows: c_int, cols: c_int) -> *mut c_void;
    fn vterm_free(vt: *mut c_void);
    fn vterm_set_utf8(vt: *mut c_void, is_utf8: c_int);
    fn vterm_set_size(vt: *mut c_void, rows: c_int, cols: c_int);
    fn vterm_input_write(vt: *mut c_void, bytes: *const c_char, len: usize) -> usize;
    fn vterm_obtain_screen(vt: *mut c_void) -> *mut c_void;
    fn vterm_screen_enable_altscreen(screen: *mut c_void, altscreen: c_int);
    fn vterm_screen_reset(screen: *mut c_void, hard: c_int);
    fn vterm_obtain_state(vt: *mut c_void) -> *mut c_void;
    fn vterm_state_get_cursorpos(state: *mut c_void, pos: *mut VTermPos);
}

static INIT: Once = Once::new();

pub struct VTerm {
    vt: *mut c_void,
    state: *mut c_void,
    rows: usize,
    cols: usize,
}

impl VTerm {
    pub fn new(rows: usize, cols: usize) -> Self {
        INIT.call_once(|| unsafe {
            vterm_check_version(0, 3);
        });
        let rows = rows.max(1) as c_int;
        let cols = cols.max(1) as c_int;
        unsafe {
            let vt = vterm_new(rows, cols);
            vterm_set_utf8(vt, 1);
            let screen = vterm_obtain_screen(vt);
            vterm_screen_enable_altscreen(screen, 1);
            let state = vterm_obtain_state(vt);
            vterm_screen_reset(screen, 1);
            Self { vt, state, rows: rows as usize, cols: cols as usize }
        }
    }

    pub fn feed(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        unsafe {
            vterm_input_write(self.vt, data.as_ptr() as *const c_char, data.len());
        }
    }

    pub fn resize(&mut self, rows: usize, cols: usize) {
        let rows = rows.max(1);
        let cols = cols.max(1);
        self.rows = rows;
        self.cols = cols;
        unsafe {
            vterm_set_size(self.vt, rows as c_int, cols as c_int);
        }
    }

    pub fn cursor(&self) -> (usize, usize) {
        let mut p = VTermPos::default();
        unsafe {
            vterm_state_get_cursorpos(self.state, &mut p);
        }
        let r = p.row.max(0).min(self.rows.saturating_sub(1) as c_int) as usize;
        let c = p.col.max(0).min(self.cols.saturating_sub(1) as c_int) as usize;
        (r, c)
    }
}

impl Drop for VTerm {
    fn drop(&mut self) {
        if !self.vt.is_null() {
            unsafe {
                vterm_free(self.vt);
            }
            self.vt = std::ptr::null_mut();
        }
    }
}
