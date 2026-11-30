//! In-memory desktop standing in for the calls the mouse lock makes, under `cfg(test)` only:
//! the cursor clip, the foreground window and the client area of a window, plus one injectable
//! failure of `win32::get_styles`. Unit tests drive
//! the engine against it, so `cargo test` never confines the real cursor or reads the real
//! foreground. State is per thread; call [`reset`] at the start of a test (with a single test
//! thread the tests share one).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;

use crate::window_state::Rect;

/// The fake virtual screen, and what an unconfined cursor reports.
pub const SCREEN: Rect = Rect {
    left: 0,
    top: 0,
    right: 1920,
    bottom: 1080,
};

pub struct Desktop {
    /// What `GetClipCursor` reports.
    pub clip: Rect,
    /// The foreground window (`0`: none).
    pub foreground: isize,
    /// Client areas in screen coordinates; a window not listed has none.
    pub clients: HashMap<isize, Rect>,
    /// Every `ClipCursor` argument that succeeded, in order.
    pub clip_calls: Vec<Option<Rect>>,
    /// Makes `ClipCursor` fail.
    pub fail_clip: bool,
    /// A file to read each time `ClipCursor` is called, to see what was on disk by then.
    pub probe: Option<PathBuf>,
    /// What `probe` held at each `ClipCursor` call (`None`: unreadable).
    pub probed: Vec<Option<String>>,
    /// Makes `win32::get_styles` fail (the first call of a style pass).
    pub fail_get_styles: bool,
}

impl Desktop {
    fn new() -> Self {
        Self {
            clip: SCREEN,
            foreground: 0,
            clients: HashMap::new(),
            clip_calls: Vec::new(),
            fail_clip: false,
            probe: None,
            probed: Vec::new(),
            fail_get_styles: false,
        }
    }
}

thread_local! {
    static DESKTOP: RefCell<Desktop> = RefCell::new(Desktop::new());
}

pub fn with<R>(f: impl FnOnce(&mut Desktop) -> R) -> R {
    DESKTOP.with_borrow_mut(f)
}

/// A free cursor, no foreground window and no recorded calls.
pub fn reset() {
    with(|d| *d = Desktop::new());
}
