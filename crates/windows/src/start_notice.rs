//! The note on the Odyssey while Samsung's engine loads for longer than usual.
//!
//! The engine puts its output window on the screen first and loads its model
//! after. Until the model is loaded that window is black, covers the whole
//! Odyssey and answers nothing. An ordinary load is over in three seconds.
//! After a graphics driver update the GPU kernels are compiled again, which
//! took 92 s on the PC it was measured on: a black screen for a minute and a
//! half with nothing to say why, on which every click reaches a window that
//! does not answer.
//!
//! The note is a small window of the worker's own thread, above the engine's,
//! shown once a load has taken longer than any ordinary one and taken away
//! when the engine's output answers.

use std::cell::Cell;

use any2odyssey_core::geometry::Rect;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontIndirectW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    SelectObject, SetBkMode, SetTextColor, DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_WORDBREAK, HDC,
    LOGFONTW, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, RegisterClassExW,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_PAINT, WM_PRINTCLIENT,
    WNDCLASSEXW, WS_POPUP,
};

use crate::win::{self, wide};

/// What the note says. The last line names the way out that works while the
/// screen is covered: the controls' own shortcut.
pub const TEXT: &str = "Any2Odyssey is preparing the 3D engine.\n\
The first start after a graphics driver update can take a minute or two.\n\
Ctrl+Alt+F10 turns 3D off.";

const CLASS_NAME: &str = "Any2OdysseyStartNotice";
/// `WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`: above the engine's
/// window, never the keyboard's window, no taskbar button.
const EX_STYLE: u32 = 0x0000_0008 | 0x0800_0000 | 0x0000_0080;
const MA_NOACTIVATE: isize = 3;
const BACKGROUND: [u8; 3] = [20, 24, 32];
const INK: [u8; 3] = [235, 238, 245];

/// Where the note goes on a screen: centred, 9/20 of its width and a seventh
/// of its height.
pub fn bounds(screen: Rect) -> Rect {
    let width = screen.width * 9 / 20;
    let height = screen.height / 7;
    Rect {
        x: screen.x + (screen.width - width) / 2,
        y: screen.y + (screen.height - height) / 2,
        width,
        height,
    }
}

fn colorref(rgb: [u8; 3]) -> COLORREF {
    COLORREF(rgb[0] as u32 | (rgb[1] as u32) << 8 | (rgb[2] as u32) << 16)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE),
        // Painted whole in WM_PAINT.
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(hwnd, &mut ps) };
            if !dc.is_invalid() {
                unsafe { draw(dc, client_of(hwnd)) };
                let _ = unsafe { EndPaint(hwnd, &ps) };
            }
            LRESULT(0)
        }
        // A picture of the window asked for by another program.
        WM_PRINTCLIENT => {
            unsafe { draw(HDC(w.0 as *mut _), client_of(hwnd)) };
            LRESULT(0)
        }
        // Destroying this window must not end the worker's loop: no
        // PostQuitMessage here, unlike the capture surface.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

fn client_of(hwnd: HWND) -> RECT {
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut client) };
    client
}

/// Fill `client` and draw [`TEXT`] centred in it, in a font sized to the
/// window so the note reads the same at every resolution.
///
/// # Safety
/// `dc` must be a device context that can be drawn to.
unsafe fn draw(dc: HDC, client: RECT) {
    let brush = unsafe { CreateSolidBrush(colorref(BACKGROUND)) };
    unsafe { FillRect(dc, &client, brush) };
    let _ = unsafe { DeleteObject(brush.into()) };

    let mut face = [0u16; 32];
    for (slot, unit) in face.iter_mut().zip("Segoe UI".encode_utf16()) {
        *slot = unit;
    }
    let font = unsafe {
        CreateFontIndirectW(&LOGFONTW {
            // Negative: the height of the characters, not of the line.
            lfHeight: -((client.bottom - client.top) / 8).max(12),
            lfWeight: 400,
            lfFaceName: face,
            ..Default::default()
        })
    };
    let previous = unsafe { SelectObject(dc, font.into()) };
    unsafe { SetBkMode(dc, TRANSPARENT) };
    unsafe { SetTextColor(dc, colorref(INK)) };
    let mut text: Vec<u16> = TEXT.encode_utf16().collect();
    let margin = (client.right - client.left) / 40;
    let mut area = RECT {
        left: client.left + margin,
        right: client.right - margin,
        ..client
    };
    // Measure first, to centre the lines between top and bottom.
    let mut measured = area;
    let flags = DT_CENTER | DT_WORDBREAK | DT_NOPREFIX;
    let height = unsafe { DrawTextW(dc, &mut text, &mut measured, flags | DT_CALCRECT) };
    area.top += ((client.bottom - client.top) - height).max(0) / 2;
    unsafe { DrawTextW(dc, &mut text, &mut area, flags) };
    unsafe { SelectObject(dc, previous) };
    let _ = unsafe { DeleteObject(font.into()) };
}

fn register_class() -> windows::core::Result<()> {
    let class = wide(CLASS_NAME);
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: unsafe { GetModuleHandleW(None)? }.into(),
        lpszClassName: PCWSTR(class.as_ptr()),
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&wc) } == 0 {
        let error = windows::core::Error::from_thread();
        if error.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
            return Err(error);
        }
    }
    Ok(())
}

/// The note's window, while it is shown. Its methods take `&self` so the
/// worker's shutdown closure can take the note away as well.
#[derive(Default)]
pub struct StartNotice {
    window: Cell<Option<HWND>>,
}

impl StartNotice {
    /// Put the note on `screen`, without taking the keyboard. Does nothing
    /// when it is already there.
    pub fn show(&self, screen: Rect) -> windows::core::Result<()> {
        if self.shown() {
            return Ok(());
        }
        register_class()?;
        let class = wide(CLASS_NAME);
        let title = wide("Any2Odyssey start notice");
        let at = bounds(screen);
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(EX_STYLE),
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WINDOW_STYLE(WS_POPUP.0),
                at.x,
                at.y,
                at.width,
                at.height,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        // It is gone before the desktop is captured; should it ever not be,
        // it does not get into the 3D picture.
        let _ = win::set_capture_excluded(hwnd);
        win::show_window(hwnd, win::SW_SHOWNOACTIVATE);
        self.window.set(Some(hwnd));
        Ok(())
    }

    pub fn shown(&self) -> bool {
        self.window.get().is_some_and(win::is_window)
    }

    /// Take the note away. Does nothing when it is not shown.
    pub fn close(&self) {
        if let Some(hwnd) = self.window.take() {
            if win::is_window(hwnd) {
                let _ = unsafe { DestroyWindow(hwnd) };
            }
        }
    }
}

impl Drop for StartNotice {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, SendMessageW, MSG, PM_REMOVE, WM_QUIT,
    };

    #[test]
    fn the_note_sits_in_the_middle_of_the_screen_it_is_given() {
        let odyssey = Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        };
        let at = bounds(odyssey);
        assert_eq!((at.width, at.height), (1728, 308));
        assert_eq!((at.x, at.y), (1056, 926));
        // A primary screen that does not start at the origin.
        let shifted = bounds(Rect {
            x: -3840,
            y: 100,
            ..odyssey
        });
        assert_eq!((shifted.x, shifted.y), (1056 - 3840, 926 + 100));
        // Three lines, the last naming the shortcut that turns 3D off.
        assert_eq!(TEXT.lines().count(), 3);
        assert!(TEXT.lines().last().unwrap().contains("Ctrl+Alt+F10"));
    }

    /// What `paint` draws into a bitmap of `width` x `height`: one
    /// `[b, g, r, _]` per pixel, top row first.
    fn rendered(width: i32, height: i32, paint: impl FnOnce(HDC)) -> Vec<[u8; 4]> {
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, GetDC, GetDIBits, ReleaseDC,
            BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
        };
        let mut pixels = vec![[0u8; 4]; (width * height) as usize];
        unsafe {
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, width, height);
            let previous = SelectObject(memory, bitmap.into());
            paint(memory);
            SelectObject(memory, previous);
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    // Negative: top row first.
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let rows = GetDIBits(
                memory,
                bitmap,
                0,
                height as u32,
                Some(pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            );
            assert_eq!(rows, height);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memory);
            ReleaseDC(None, screen);
        }
        pixels
    }

    fn light(p: &[u8; 4]) -> bool {
        p[0] > 160 && p[1] > 160 && p[2] > 160
    }

    /// At the size it has on the Odyssey: three lines of light text on the
    /// dark ground, all of it inside the window.
    #[test]
    fn the_note_is_drawn_whole_in_light_text_on_a_dark_ground() {
        let at = bounds(Rect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        });
        let (width, height) = (at.width, at.height);
        let pixels = rendered(width, height, |dc| unsafe {
            draw(
                dc,
                RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                },
            )
        });
        let ground = [BACKGROUND[2], BACKGROUND[1], BACKGROUND[0]];
        assert_eq!(pixels[0][..3], ground, "the corner is not the ground");
        // Rows and columns that hold text.
        let row = |y: i32| &pixels[(y * width) as usize..((y + 1) * width) as usize];
        let inked: Vec<bool> = (0..height).map(|y| row(y).iter().any(light)).collect();
        let lines = inked.windows(2).filter(|w| !w[0] && w[1]).count();
        assert_eq!(lines, 3, "the text does not stand in three lines");
        let (top, bottom) = (
            inked.iter().position(|&i| i).unwrap() as i32,
            inked.iter().rposition(|&i| i).unwrap() as i32,
        );
        let columns: Vec<i32> = (0..width)
            .filter(|&x| (0..height).any(|y| light(&pixels[(y * width + x) as usize])))
            .collect();
        let (left, right) = (columns[0], *columns.last().unwrap());
        // Nothing cut off: clear ground all round, and the block centred.
        assert!(
            top > height / 10 && bottom < height - height / 10,
            "{top}..{bottom}"
        );
        assert!(
            left > width / 40 && right < width - width / 40,
            "{left}..{right}"
        );
        assert!(
            (top - (height - 1 - bottom)).abs() <= height / 10,
            "{top}..{bottom}"
        );
        assert!(
            (left - (width - 1 - right)).abs() <= width / 40,
            "{left}..{right}"
        );
        // The longest line takes most of the width: the text is large.
        assert!(right - left > width * 6 / 10, "{left}..{right}");
    }

    #[test]
    fn showing_and_closing_the_note_leaves_the_message_loop_running() {
        // A screen of the Odyssey's size, off every screen there is: the test
        // must not put a note on anybody's desktop.
        let nowhere = Rect {
            x: -30000,
            y: -30000,
            width: 3840,
            height: 2160,
        };
        let size = bounds(nowhere);
        let notice = StartNotice::default();
        assert!(!notice.shown());
        notice.show(nowhere).unwrap();
        assert!(notice.shown());
        let first = notice.window.get();
        // A second request keeps the window that is there.
        notice.show(nowhere).unwrap();
        assert_eq!(notice.window.get(), first);
        // The window itself draws the note, at its own size, when asked for
        // its picture. (It keeps out of screen captures, so this is the one
        // way a program gets to see it.)
        let hwnd = first.unwrap();
        let pixels = rendered(size.width, size.height, |dc| {
            // PRF_CLIENT
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_PRINTCLIENT,
                    Some(WPARAM(dc.0 as usize)),
                    Some(LPARAM(4)),
                )
            };
        });
        let ground = [BACKGROUND[2], BACKGROUND[1], BACKGROUND[0]];
        assert_eq!(pixels[0][..3], ground);
        assert_eq!(pixels[pixels.len() - 1][..3], ground);
        assert!(pixels.iter().filter(|p| light(p)).count() > 500);
        notice.close();
        assert!(!notice.shown());
        notice.close();
        // Destroying it posted no WM_QUIT: the worker's loop goes on.
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            assert_ne!(msg.message, WM_QUIT, "closing the note ended the loop");
            unsafe { DispatchMessageW(&msg) };
        }
    }
}
