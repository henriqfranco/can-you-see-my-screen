//! The settings screen: which apps your friends hear, with the live sound wave of each one to tell them apart.

use std::collections::{BTreeMap, VecDeque};

use gpui::{
    App, AppContext as _, Bounds, Context, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Task, Window, canvas, div, fill, point, px,
    size,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    h_flex,
    notification::Notification,
    switch::Switch,
    v_flex,
};
use tokio::sync::mpsc;

use crate::{
    capture::{self, Sound},
    saved,
};

/// How many moments of each app's sound are on the screen: about three seconds.
const BARS: usize = 64;

/// Dropping it, by closing the dialog, stops listening to the apps.
struct Settings {
    /// The latest levels of each app, by (always left out, name). Whoever goes quiet stays, so the list doesn't jump.
    waves: BTreeMap<(bool, String), VecDeque<f32>>,
    failed: bool,
    _listening: Sound,
    _updates: Task<()>,
}

/// Brings back the choices from the last time.
pub fn load() {
    for app in saved::load(saved::LEFT_OUT).lines() {
        capture::leave_out(app, true);
    }
}

pub fn open(window: &mut Window, cx: &mut App) {
    let settings = cx.new(Settings::new);
    window.open_dialog(cx, move |dialog, _, cx| {
        dialog.w(px(600.)).bg(cx.theme().popover).title("Settings").child(settings.clone()).footer(
            DialogFooter::new()
                .child(Button::new("done").primary().label("Done").on_click(|_, window, cx| window.close_dialog(cx))),
        )
    });
}

impl Settings {
    fn new(cx: &mut Context<Self>) -> Self {
        let (apps, mut measured) = mpsc::unbounded_channel();
        Self {
            // Apps left out before are listed even if closed, so that they can be turned back on.
            waves: capture::left_out().into_iter().map(|app| ((false, app), VecDeque::new())).collect(),
            failed: false,
            _listening: capture::watch_apps(apps),
            _updates: cx.spawn(async move |this, cx| {
                while let Some(apps) = measured.recv().await {
                    this.update(cx, |this, cx| this.measure(apps, cx)).ok();
                }
                this.update(cx, |this, cx| {
                    this.failed = true;
                    cx.notify();
                })
                .ok();
            }),
        }
    }

    fn measure(&mut self, apps: Vec<capture::App>, cx: &mut Context<Self>) {
        // A browser, for example, opens one sound for each tab.
        let mut levels = BTreeMap::new();
        for app in apps {
            let level = levels.entry((app.always_out, app.name)).or_insert(0_f32);
            *level = level.max(app.level);
        }
        for app in levels.keys() {
            self.waves.entry(app.clone()).or_default();
        }
        for (app, wave) in &mut self.waves {
            wave.push_back(levels.get(app).copied().unwrap_or(0.0));
            if wave.len() > BARS {
                wave.pop_front();
            }
        }
        cx.notify();
    }

    fn share(&mut self, app: &str, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        capture::leave_out(app, !on);
        let left_out: Vec<String> = capture::left_out().into_iter().collect();
        if let Err(error) = saved::save(saved::LEFT_OUT, &left_out.join("\n")) {
            eprintln!("saving the apps left out: {error:#}");
            let text = "Couldn't save this choice. It lasts until you close the app.";
            window.push_notification(Notification::warning(text), cx);
        }
        cx.notify();
    }

    fn render_app(
        &self,
        (always_out, name): &(bool, String),
        wave: &VecDeque<f32>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let shared = !always_out && !capture::is_left_out(name);
        let muted = cx.theme().muted_foreground;
        let status = match (always_out, shared) {
            (true, _) => "Always left out",
            (_, true) => "Friends hear it",
            _ => "Left out",
        };
        let app = name.clone();
        h_flex()
            .p_3()
            .gap_4()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .w(px(150.))
                    .flex_none()
                    .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                    .child(div().text_xs().text_color(muted).child(status)),
            )
            .child(draw_wave(wave.clone(), if shared { cx.theme().slider_bar } else { muted.opacity(0.5) }))
            .child(
                Switch::new(SharedString::from(format!("{name} {always_out}")))
                    .checked(shared)
                    .disabled(*always_out)
                    .accessibility_label(format!("Share the sound of {name}"))
                    .on_change(cx.listener(move |this, on: &bool, window, cx| this.share(&app, *on, window, cx))),
            )
    }
}

/// The newest moment comes in on the right and pushes the others to the left.
fn draw_wave(wave: VecDeque<f32>, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |area, _, window, _| {
            let step = area.size.width / BARS as f32;
            for (age, level) in wave.iter().rev().enumerate() {
                // The square root makes quiet sounds visible too.
                let height = (area.size.height * level.sqrt().min(1.0)).max(px(2.));
                let corner = point(area.right() - step * (age + 1) as f32, area.center().y - height / 2.);
                window.paint_quad(fill(Bounds::new(corner, size(step * 0.6, height)), color).corner_radii(step * 0.3));
            }
        },
    )
    .flex_1()
    .h(px(40.))
}

impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Cuts the last row in half, so that it is clear there are more.
        let height = px(340.).min(window.viewport_size().height - px(240.));
        let apps: Vec<_> =
            self.waves.iter().map(|(app, wave)| self.render_app(app, wave, cx).into_any_element()).collect();
        let muted = cx.theme().muted_foreground;
        let message = if self.failed {
            Some("Couldn't listen to your apps. Close Settings and try again.")
        } else if apps.is_empty() {
            Some("No app is playing sound. Play something and it shows up here.")
        } else {
            None
        };
        v_flex()
            .pt_3()
            .gap_4()
            .text_sm()
            .child(v_flex().child("Apps your friends hear").child(div().text_xs().text_color(muted).child(
                "Turn off the ones to leave out when you share. Play something in an app to see its wave move.",
            )))
            .child(match message {
                Some(text) => div().py_4().text_center().text_color(muted).child(text).into_any_element(),
                None => v_flex().id("apps").max_h(height).gap_2().overflow_y_scroll().children(apps).into_any_element(),
            })
    }
}
