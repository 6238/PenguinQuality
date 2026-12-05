//! Window dragging that survives crossing onto a monitor with different scaling (pit laptop at
//! 200%, external screen at 150%).
//!
//! Windows' own drag loop resizes the window around its *center* when the scale changes
//! mid-drag. A tall window then lands almost exactly half on each screen, flips back to the old
//! scale, grows, flips again, and sticks at the edge until the mouse is released. The drag loop
//! owns the window position while it runs, so the app can't correct it from inside.
//!
//! Instead, a title-bar drag (`WM_NCLBUTTONDOWN` on the caption, which is also what egui's
//! `StartDrag` sends) is handled here: capture the mouse and, on each move, place the window so
//! the grabbed spot stays under the cursor at the same fraction of the window's size. After a
//! scale change most of the window is already on the new screen, so it can't flip back.
//! Maximized windows keep Windows' drag (it restores them as you pull them off).

#[cfg(windows)]
mod imp {
    use std::sync::Mutex;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, ReleaseCapture, SetCapture, VK_LBUTTON,
    };
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetWindowRect, IsZoomed, PostMessageW, SetForegroundWindow, SetWindowPos,
        HTCAPTION, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, WM_CAPTURECHANGED, WM_EXITSIZEMOVE,
        WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCLBUTTONDOWN,
    };

    /// Where the drag grabbed the window, as a fraction of its width and height. One window per
    /// process, so one slot is enough.
    static GRAB: Mutex<Option<(f64, f64)>> = Mutex::new(None);
    const SUBCLASS_ID: usize = 0x5051_4450;

    pub fn install(cc: &eframe::CreationContext<'_>) {
        let Ok(handle) = cc.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(win) = handle.as_raw() else {
            return;
        };
        let hwnd = win.hwnd.get() as HWND;
        unsafe {
            SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0);
        }
    }

    fn grab() -> std::sync::MutexGuard<'static, Option<(f64, f64)>> {
        GRAB.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// End a drag. winit's `drag_window` marks the window as dragging until it sees
    /// `WM_EXITSIZEMOVE` (normally sent when Windows' drag loop ends) and ignores further drags
    /// until then, so send it one.
    unsafe fn end_drag(hwnd: HWND, release: bool) {
        if grab().take().is_some() {
            if release {
                ReleaseCapture();
            }
            PostMessageW(hwnd, WM_EXITSIZEMOVE, 0, 0);
        }
    }

    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        match msg {
            WM_NCLBUTTONDOWN if wparam == HTCAPTION as WPARAM && IsZoomed(hwnd) == 0 => {
                let mut rect: RECT = std::mem::zeroed();
                let mut cursor: POINT = std::mem::zeroed();
                if GetWindowRect(hwnd, &mut rect) != 0 && GetCursorPos(&mut cursor) != 0 {
                    *grab() = Some(grab_fraction(rect, cursor));
                    SetForegroundWindow(hwnd);
                    SetCapture(hwnd);
                    return 0;
                }
            }
            WM_MOUSEMOVE => {
                let frac = *grab();
                if let Some(frac) = frac {
                    // The button can come up somewhere we never hear about.
                    if GetAsyncKeyState(VK_LBUTTON as i32) as u16 & 0x8000 == 0 {
                        end_drag(hwnd, true);
                    } else {
                        let mut rect: RECT = std::mem::zeroed();
                        let mut cursor: POINT = std::mem::zeroed();
                        if GetWindowRect(hwnd, &mut rect) != 0 && GetCursorPos(&mut cursor) != 0 {
                            let (x, y) = place(rect, cursor, frac);
                            if (x, y) != (rect.left, rect.top) {
                                SetWindowPos(
                                    hwnd,
                                    std::ptr::null_mut(),
                                    x,
                                    y,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                                );
                            }
                        }
                    }
                }
            }
            WM_LBUTTONUP => end_drag(hwnd, true),
            // Another window took the mouse.
            WM_CAPTURECHANGED if lparam as HWND != hwnd => end_drag(hwnd, false),
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }

    /// Where in `rect` the cursor is, as fractions of its width and height.
    pub(super) fn grab_fraction(rect: RECT, cursor: POINT) -> (f64, f64) {
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let fx = (cursor.x - rect.left) as f64 / w.max(1) as f64;
        let fy = (cursor.y - rect.top) as f64 / h.max(1) as f64;
        (fx.clamp(0.0, 1.0), fy.clamp(0.0, 1.0))
    }

    /// Top-left that puts `cursor` at `frac` of a window the size of `rect`.
    pub(super) fn place(rect: RECT, cursor: POINT, frac: (f64, f64)) -> (i32, i32) {
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        (
            cursor.x - (frac.0 * w as f64).round() as i32,
            cursor.y - (frac.1 * h as f64).round() as i32,
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn shrunk_window_keeps_the_grabbed_spot_under_the_cursor() {
            // 2360x1600 at 200%, grabbed 20 px down and 1500 px in.
            let before = RECT {
                left: 200,
                top: 150,
                right: 2560,
                bottom: 1750,
            };
            let frac = grab_fraction(before, POINT { x: 1700, y: 170 });
            // Now 1770x1200 at 150%, cursor 830 px above the screen edge at y = 0.
            let shrunk = RECT {
                left: 575,
                top: -600,
                right: 2345,
                bottom: 600,
            };
            let (x, y) = place(shrunk, POINT { x: 1700, y: -830 }, frac);
            assert_eq!((x, y), (1700 - 1125, -830 - 15));
            // Mostly above the edge, so the scale won't flip back.
            let above = -y;
            assert!(above > 1200 - above);
        }
    }
}

#[cfg(windows)]
pub use imp::install;

#[cfg(not(windows))]
pub fn install(_cc: &eframe::CreationContext<'_>) {}
