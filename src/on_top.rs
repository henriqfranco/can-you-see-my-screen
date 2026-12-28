//! Keeps the Picture in Picture window above the others, which GPUI has no option for.

use anyhow::Result;
use gpui::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Space between the window and the corner of the screen.
pub const MARGIN: f32 = 24.;

/// Also moves the window to its corner, because window managers ignore the position a new window asks for.
/// Does nothing on a pure Wayland session, where only the person can do it, from the window's menu.
#[cfg(target_os = "linux")]
pub fn keep_on_top(window: &Window) -> Result<()> {
    use x11rb::{
        connection::Connection as _,
        protocol::{
            randr::ConnectionExt as _,
            xproto::{ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask},
        },
    };

    let RawWindowHandle::Xcb(handle) = HasWindowHandle::window_handle(window)?.as_raw() else { return Ok(()) };
    let (x11, screen) = x11rb::connect(None)?;
    let root = x11.setup().roots[screen].root;
    let id = handle.window.get();
    let atom = |name: &str| anyhow::Ok(x11.intern_atom(false, name.as_bytes())?.reply()?.atom);
    let add = 1;
    let from_an_app = 1;
    // Sticky: it follows the person to the other workspaces.
    let state = [add, atom("_NET_WM_STATE_ABOVE")?, atom("_NET_WM_STATE_STICKY")?, from_an_app, 0];
    let message = ClientMessageEvent::new(32, id, atom("_NET_WM_STATE")?, state);
    let window_manager = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    x11.send_event(false, root, window_manager, message)?.check()?;

    // The person has just clicked the button, so the pointer is on the monitor they are using.
    let pointer = x11.query_pointer(root)?.reply()?;
    let (x, y) = (i32::from(pointer.root_x), i32::from(pointer.root_y));
    let corner = x11.randr_get_monitors(root, true)?.reply()?.monitors.iter().find_map(|monitor| {
        let (left, top) = (i32::from(monitor.x), i32::from(monitor.y));
        let (right, bottom) = (left + i32::from(monitor.width), top + i32::from(monitor.height));
        ((left..right).contains(&x) && (top..bottom).contains(&y)).then_some((right, bottom))
    });
    if let Some((right, bottom)) = corner {
        let scale = window.scale_factor();
        let distance = |side: gpui::Pixels| ((f32::from(side) + MARGIN) * scale) as i32;
        let size = window.bounds().size;
        let place = ConfigureWindowAux::new().x(right - distance(size.width)).y(bottom - distance(size.height));
        x11.configure_window(id, &place)?.check()?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn keep_on_top(window: &Window) -> Result<()> {
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos},
    };

    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window)?.as_raw() else { return Ok(()) };
    let window = HWND(handle.hwnd.get() as _);
    // SAFETY: the handle was borrowed from a window that is still open.
    unsafe { SetWindowPos(window, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE)? };
    Ok(())
}
