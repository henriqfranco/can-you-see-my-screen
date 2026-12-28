//! Can you see my screen? Share your screen with friends, without accounts and without Discord's sound.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod awake;
mod capture;
mod on_top;
mod room;
mod saved;
mod settings;
mod ui;
mod update;
mod video;

use std::sync::Arc;

use gpui::{
    App, AppContext as _, Bounds, WindowBounds, WindowDecorations, WindowOptions, black, px, rgb, rgba, size, white,
};
use gpui_component::{Root, Theme, ThemeMode, TitleBar};

/// The app has no terminal on Windows: without this box, failing to open would look like nothing happened.
fn alert(text: &str) {
    eprintln!("{text}");
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
        use windows::core::{HSTRING, w};
        // SAFETY: the texts outlive the call and `None` is a valid owner window.
        unsafe { MessageBoxW(None, &HSTRING::from(text), w!("Can you see my screen?"), MB_ICONERROR) };
    }
}

fn main() {
    #[cfg(windows)]
    std::panic::set_hook(Box::new(|panic| {
        if std::thread::current().name() == Some("main") {
            alert(&format!("The app ran into an error and will close.\n\n{panic}"));
        }
    }));
    let app = gpui_platform::application().with_assets(gpui_kit_assets::AllAssets);
    // Wayland doesn't let a window stay on top of the others, which Picture in Picture needs; its X11 support does.
    #[cfg(target_os = "linux")]
    let app = if x11rb::connect(None).is_ok() {
        let x11 = gpui::GraphicalEnvironment { wayland_display: None, ..gpui::GraphicalEnvironment::detect() };
        app.with_windowing(gpui::WindowingRequest::Windowed(x11))
    } else {
        app
    };
    app.run(|cx: &mut App| {
        gpui_component::init(cx);
        ui::init(cx);
        settings::load();
        Theme::change(ThemeMode::Dark, None, cx);
        Theme::update(cx, |theme| {
            let near_black = rgb(0x0b0812).into();
            let purple = rgb(0x7c3aed).into();
            let light_purple = rgb(0x8a4bf2).into();
            let dark_purple = rgb(0x6d28d9).into();
            let line = rgb(0x261d3a).into();
            theme.background = black();
            theme.sidebar = near_black;
            theme.title_bar = near_black;
            theme.popover = near_black;
            theme.border = line;
            theme.title_bar_border = line;
            theme.input = rgb(0x3d2f5c).into();
            theme.accent = rgb(0x2a1a4a).into();
            theme.primary = purple;
            theme.primary_hover = light_purple;
            theme.primary_active = dark_purple;
            theme.primary_foreground = white();
            theme.button_primary = purple;
            theme.button_primary_hover = light_purple;
            theme.button_primary_active = dark_purple;
            theme.button_primary_foreground = white();
            theme.selection = rgba(0x7c3aed80).into();
            theme.ring = rgb(0xa78bfa).into();
            theme.slider_bar = light_purple;
        });

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1120.), px(720.)), cx))),
            window_min_size: Some(size(px(720.), px(520.))),
            app_id: Some("can-you-see-my-screen".into()),
            window_decorations: Some(WindowDecorations::Client),
            // Only X11 uses this one: Windows takes the icon from the program and Wayland from the applications menu.
            icon: image::load_from_memory(include_bytes!("../assets/icon.png"))
                .ok()
                .map(|icon| Arc::new(icon.into_rgba8())),
            ..TitleBar::window_options()
        };
        let window = cx.open_window(options, |window, cx| {
            window.set_window_title("Can you see my screen?");
            let main_window = window.window_handle().window_id();
            cx.on_window_closed(move |cx, closed| {
                if closed == main_window {
                    cx.quit();
                }
            })
            .detach();
            let main = cx.new(|cx| ui::Main::new(window, cx));
            // Strong reference: the window dies before this callback, and the room has to outlive it to say goodbye.
            let closing = main.clone();
            cx.on_app_quit(move |cx| {
                let leaving = closing.update(cx, |main, _| main.close_room());
                async move {
                    if let Some(leaving) = leaving {
                        leaving.await.ok();
                    }
                }
            })
            .detach();
            cx.new(|cx| Root::new(main, window, cx))
        });
        cx.spawn(async move |cx| {
            if let Err(error) = window.await {
                alert(&format!("Couldn't open the window: {error:#}"));
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });
}
