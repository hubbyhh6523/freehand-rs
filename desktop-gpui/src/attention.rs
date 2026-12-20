//! Asks the taskbar to flash this window's button, as the Electron app did when a turn
//! ended while the person was looking elsewhere. The only unsafe code in the app is here.

use gpui::Window;

/// What a flash is for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Flash {
    /// Blink the taskbar button until the window is brought forward.
    Until,
    /// Stop blinking.
    Stop,
}

/// Counts turns that ended while the window was not in front, so a flash is asked for
/// once per quiet stretch and cleared when the person comes back.
#[derive(Debug, Default)]
pub struct Unseen {
    turns: u32,
}

impl Unseen {
    /// A turn ended. `in_front` is whether the window has the focus now.
    /// Returns the flash to ask for, if any.
    pub fn turn_ended(&mut self, in_front: bool) -> Option<Flash> {
        if in_front {
            return None;
        }
        self.turns += 1;
        // Only the first turn starts the blinking: the button keeps blinking by itself.
        (self.turns == 1).then_some(Flash::Until)
    }

    /// The window came to the front.
    pub fn came_back(&mut self) -> Option<Flash> {
        let was = self.turns > 0;
        self.turns = 0;
        was.then_some(Flash::Stop)
    }

    #[cfg(test)]
    pub fn count(&self) -> u32 {
        self.turns
    }
}

#[cfg(windows)]
pub fn flash(window: &Window, what: Flash) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FlashWindowEx, FLASHWINFO, FLASHW_STOP, FLASHW_TIMERNOFG, FLASHW_TRAY,
    };
    // `Window` has its own `window_handle()` (a GPUI handle): name the trait's.
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let info = FLASHWINFO {
        cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
        hwnd: win32.hwnd.get() as *mut core::ffi::c_void,
        dwFlags: match what {
            // Taskbar button only, and keep going until the window is in front.
            Flash::Until => FLASHW_TRAY | FLASHW_TIMERNOFG,
            Flash::Stop => FLASHW_STOP,
        },
        uCount: 0,
        dwTimeout: 0,
    };
    // SAFETY: `info` is fully set, `cbSize` is its size, and the handle belongs to this
    // process's own live window (the borrow of `window` keeps it alive for the call).
    unsafe {
        FlashWindowEx(&info);
    }
}

#[cfg(not(windows))]
pub fn flash(_window: &Window, _what: Flash) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_ending_in_front_asks_for_nothing() {
        let mut u = Unseen::default();
        assert_eq!(u.turn_ended(true), None);
        assert_eq!(u.count(), 0);
        assert_eq!(u.came_back(), None);
    }

    #[test]
    fn only_the_first_unseen_turn_starts_the_flashing() {
        let mut u = Unseen::default();
        assert_eq!(u.turn_ended(false), Some(Flash::Until));
        assert_eq!(u.turn_ended(false), None);
        assert_eq!(u.count(), 2);
    }

    #[test]
    fn coming_back_stops_it_once_and_starts_over() {
        let mut u = Unseen::default();
        u.turn_ended(false);
        assert_eq!(u.came_back(), Some(Flash::Stop));
        assert_eq!(u.came_back(), None);
        assert_eq!(u.turn_ended(false), Some(Flash::Until));
    }
}
