//! The app's two screens: home (name, create, join) and room.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering::Relaxed},
};

use anyhow::Result;
use gpui::{
    Anchor, App, AppContext as _, Bounds, ClickEvent, Context, Entity, FocusHandle, Image, ImageFormat,
    InteractiveElement as _, IntoElement, MouseButton, ObjectFit, ParentElement as _, Render, RenderImage,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _, Subscription, Task, Window,
    WindowBounds, WindowControlArea, WindowDecorations, WindowHandle, WindowOptions, actions, black, div, img, point,
    prelude::FluentBuilder as _, px, size, white,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    clipboard::Clipboard,
    dialog::DialogFooter,
    h_flex,
    input::{Input, InputEvent, InputState},
    notification::Notification,
    progress::Progress,
    slider::{Slider, SliderEvent, SliderState},
    switch::Switch,
    v_flex, window_border,
};
use gpui_kit_assets::IconName;
use tokio::sync::{mpsc, watch};

use crate::{
    audio::{self, AudioInput, Volume},
    awake::Awake,
    capture::{self, Capture, Event, Sound},
    on_top::{MARGIN, keep_on_top},
    room::{self, Down, Id, Incoming, Peer, RT, Room, Up},
    saved, settings, update,
    video::{self, Quality, Streamer},
};

actions!(room, [ToggleFullscreen, ExitFullscreen]);

pub struct Main {
    name: Entity<InputState>,
    code: Entity<InputState>,
    volume: Volume,
    volume_slider: Entity<SliderState>,
    quality: Quality,
    share_sound: Arc<AtomicBool>,
    focus: FocusHandle,
    logo: Arc<Image>,
    busy: Option<Busy>,
    error: Option<SharedString>,
    /// The tag of a newer version, when there is one.
    new_version: Option<String>,
    session: Option<Session>,
    pip: Option<WindowHandle<Pip>>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy, PartialEq)]
enum Busy {
    Creating,
    Joining,
    /// How much of the new version was downloaded, up to 100.
    Updating(u8),
}

/// Everything that exists while in a room. Dropping it ends capture, sound and video.
struct Session {
    room: Room,
    you: Id,
    peers: Vec<Peer>,
    watching: Option<Id>,
    image: Option<Arc<RenderImage>>,
    awake: Option<Awake>,
    share: Option<Share>,
    /// The system's screen picker is open. Dropping the task, by leaving the room for example, ignores a late choice.
    picker: Option<Task<()>>,
    _tasks: Vec<Task<()>>,
}

impl Session {
    fn watched(&self) -> Option<&Peer> {
        self.peers.iter().find(|p| Some(p.id) == self.watching)
    }
}

/// Your screen going out to the room.
struct Share {
    streamer: Streamer,
    _sound: Sound,
    _events: Task<()>,
    /// The capture and its own events, replaced together: the end of the previous screen must not end the share.
    _screen: (Capture, Task<()>),
}

impl Main {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved_name = saved::load(saved::NAME);
        let known = !saved_name.is_empty();
        let name = cx
            .new(|cx| InputState::new(window, cx).placeholder("What your friends call you").default_value(saved_name));
        let code = cx.new(|cx| InputState::new(window, cx).placeholder("XXXX-XXXX-XXXX"));
        let volume = Volume::new(1.0);
        let volume_slider = cx.new(|_| SliderState::new().min(0.0).max(1.0).step(0.01).default_value(1.0));
        let first = if known { &code } else { &name };
        first.update(cx, |input, cx| input.focus(window, cx));
        let check = RT.spawn(update::check());
        cx.spawn(async move |this, cx| match check.await.unwrap_or_else(|error| Err(error.into())) {
            Ok(tag) => {
                _ = this.update(cx, |this, cx| {
                    this.new_version = tag;
                    cx.notify();
                })
            }
            // Without internet, for example. The next start tries again.
            Err(error) => eprintln!("looking for updates: {error:#}"),
        })
        .detach();
        let _subscriptions = vec![
            // Entering full screen hides the sidebar; if the focus was there, Esc and F11 would stop working.
            cx.on_focus_lost(window, |this, window, cx| this.focus.focus(window, cx)),
            cx.subscribe_in(&code, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.join(window, cx);
                }
            }),
            cx.subscribe(&volume_slider, |this, _, event: &SliderEvent, _| {
                if let SliderEvent::Change(value) = event {
                    this.volume.set(value.start());
                }
            }),
        ];
        Self {
            name,
            code,
            volume,
            volume_slider,
            quality: Quality::default(),
            share_sound: Arc::new(AtomicBool::new(true)),
            focus: cx.focus_handle(),
            logo: Arc::new(Image::from_bytes(ImageFormat::Png, include_bytes!("../assets/logo-inverted.png").to_vec())),
            busy: None,
            error: None,
            new_version: None,
            session: None,
            pip: None,
            _subscriptions,
        }
    }

    // ------------------------------------------------------------ join and leave

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(name) = self.ready_name(window, cx) {
            self.connect(Busy::Creating, room::create(name), window, cx);
        }
    }

    fn join(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.ready_name(window, cx) else { return };
        match room::normalize_code(&self.code.read(cx).value()) {
            Some(code) => self.connect(Busy::Joining, room::join(code, name), window, cx),
            None => self.fail("The code has 12 letters and numbers, like K7QF-2MXP-9TRA.", cx),
        }
    }

    fn ready_name(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        if self.busy.is_some() {
            return None;
        }
        let name = self.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.name.update(cx, |input, cx| input.focus(window, cx));
            self.fail("Enter your name first.", cx);
            return None;
        }
        if let Err(error) = saved::save(saved::NAME, &name) {
            eprintln!("saving the name: {error:#}");
        }
        Some(name)
    }

    fn fail(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.error = Some(message.into());
        cx.notify();
    }

    fn connect(
        &mut self,
        kind: Busy,
        connection: impl Future<Output = Result<(Room, Incoming)>> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = Some(kind);
        self.error = None;
        cx.notify();
        let connection = RT.spawn(connection);
        cx.spawn_in(window, async move |this, cx| {
            let result = connection.await.unwrap_or_else(|error| Err(error.into()));
            this.update_in(cx, |this, window, cx| {
                this.busy = None;
                match result {
                    Ok((room, incoming)) => this.enter(room, incoming, window, cx),
                    Err(error) => this.fail(error.to_string(), cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Closes this version and opens the new one in its place.
    fn update_app(&mut self, cx: &mut Context<Self>) {
        let Some(tag) = self.new_version.clone().filter(|_| self.busy.is_none()) else { return };
        self.busy = Some(Busy::Updating(0));
        self.error = None;
        cx.notify();
        let (progress, mut downloaded) = watch::channel(0);
        let install = RT.spawn(async move { update::install(&tag, progress).await });
        cx.spawn(async move |this, cx| {
            while downloaded.changed().await.is_ok() {
                let percent = *downloaded.borrow_and_update();
                this.update(cx, |this, cx| {
                    this.busy = Some(Busy::Updating(percent));
                    cx.notify();
                })
                .ok();
            }
            let result = install.await.unwrap_or_else(|error| Err(error.into()));
            this.update(cx, |this, cx| {
                this.busy = None;
                match result {
                    Ok(()) => cx.quit(),
                    Err(error) => {
                        eprintln!("update: {error:#}");
                        this.fail(format!("Couldn't update: {error}."), cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn enter(&mut self, room: Room, incoming: Incoming, window: &mut Window, cx: &mut Context<Self>) {
        let Incoming { mut control, video, audio } = incoming;
        audio::start_player(audio, self.volume.clone());
        let mut images = video::start_decoder(video, room.out.control.clone());
        let _tasks = vec![
            cx.spawn_in(window, async move |this, cx| {
                while let Some(message) = control.recv().await {
                    if this.update_in(cx, |this, window, cx| this.on_message(message, window, cx)).is_err() {
                        return;
                    }
                }
                this.update_in(cx, |this, window, cx| {
                    this.leave(window, cx);
                    this.fail("The room was closed or the connection dropped.", cx);
                })
                .ok();
            }),
            cx.spawn_in(window, async move |this, cx| {
                while images.changed().await.is_ok() {
                    let image = images.borrow_and_update().clone();
                    this.update_in(cx, |this, window, cx| {
                        let watching = this.session.as_ref().and_then(|s| s.watching);
                        if let Some((_, image)) = image.filter(|(from, _)| Some(*from) == watching) {
                            this.show(Some(image), window, cx);
                        }
                    })
                    .ok();
                }
            }),
        ];
        self.session = Some(Session {
            room,
            you: Id::MAX,
            peers: Vec::new(),
            watching: None,
            image: None,
            awake: None,
            share: None,
            picker: None,
            _tasks,
        });
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show(None, window, cx);
        if window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        window.close_dialog(cx);
        self.close_room();
        cx.notify();
    }

    /// Closes the connection and tells the others; also used when the app closes.
    pub fn close_room(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        self.session.take().map(|session| session.room.leave())
    }

    // ------------------------------------------------------------ in the room

    fn on_message(&mut self, message: Down, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &mut self.session else { return };
        match message {
            Down::NeedKey { slow } => {
                if let Some(share) = &session.share {
                    share.streamer.need_key(slow);
                }
            }
            Down::Room { you, peers } => {
                session.you = you;
                session.peers = peers;
                // Watching only starts with a click on a name, never by itself.
                if session.watching.is_some() && !session.watched().is_some_and(|p| p.sharing) {
                    self.watch(None, window, cx);
                }
                cx.notify();
            }
        }
    }

    fn watch(&mut self, target: Option<Id>, window: &mut Window, cx: &mut Context<Self>) {
        self.show(None, window, cx);
        if let Some(session) = &mut self.session {
            session.watching = target;
            session.room.out.control.send(Up::Watch(target)).ok();
            match target {
                Some(_) => _ = session.awake.get_or_insert_with(Awake::new),
                None => session.awake = None,
            }
        }
        if target.is_none() && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
    }

    fn show(&mut self, image: Option<Arc<RenderImage>>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &mut self.session else { return };
        // Every frame is a new texture; without dropping the previous one, the graphics card's memory fills up.
        if let Some(old) = std::mem::replace(&mut session.image, image) {
            cx.drop_image(old, Some(window));
        }
        cx.notify();
    }

    /// Opens the system's screen picker. While sharing, the current screen stays on until another one is chosen.
    fn choose_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_mut().filter(|s| s.picker.is_none()) else { return };
        let out = &session.room.out;
        let (input, first) = if let Some(share) = &session.share {
            (share.streamer.input(), None)
        } else {
            let audio = match AudioInput::new(self.share_sound.clone(), out.audio.clone()) {
                Ok(audio) => audio,
                Err(error) => return window.push_notification(Notification::error(error.to_string()), cx),
            };
            let (events, happened) = mpsc::unbounded_channel();
            let streamer = Streamer::start(self.quality, out.video.clone(), events.clone());
            (streamer.input(), Some((streamer, audio, events, happened)))
        };
        let (events, happened) = mpsc::unbounded_channel();
        let capture = RT.spawn(capture::start(input, events));
        session.picker = Some(cx.spawn_in(window, async move |this, cx| {
            let result = capture.await.unwrap_or_else(|error| Err(error.into()));
            this.update_in(cx, |this, window, cx| {
                let Some(session) = &mut this.session else { return };
                session.picker = None;
                match result {
                    Ok(Some(capture)) => {
                        let _screen = (capture, Self::listen(happened, window, cx));
                        if let Some((streamer, audio, events, happened)) = first {
                            let _sound = capture::start_sound(audio, events);
                            let _events = Self::listen(happened, window, cx);
                            session.share = Some(Share { streamer, _sound, _events, _screen });
                            session.room.out.control.send(Up::Sharing(true)).ok();
                        } else if let Some(share) = &mut session.share {
                            share._screen = _screen;
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let text = format!("Couldn't share your screen: {error:#}");
                        window.push_notification(Notification::error(text), cx);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn listen(mut happened: mpsc::UnboundedReceiver<Event>, window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            let mut warned = false;
            while let Some(event) = happened.recv().await {
                this.update_in(cx, |this, window, cx| match event {
                    Event::Ended(result) => {
                        this.stop_sharing(cx);
                        if let Err(error) = result {
                            let text = format!("Sharing stopped: {error:#}");
                            window.push_notification(Notification::error(text), cx);
                        }
                    }
                    Event::NoSound if !warned => {
                        warned = true;
                        let text = "Your screen is being shared, but some of your computer's sound isn't.";
                        window.push_notification(Notification::warning(text), cx);
                    }
                    Event::NoSound => {}
                })
                .ok();
            }
        })
    }

    fn stop_sharing(&mut self, cx: &mut Context<Self>) {
        if let Some(session) = &mut self.session {
            session.share = None;
            session.picker = None;
            session.room.out.control.send(Up::Sharing(false)).ok();
        }
        cx.notify();
    }

    fn set_quality(&mut self, quality: Quality, cx: &mut Context<Self>) {
        self.quality = quality;
        if let Some(share) = self.session.as_ref().and_then(|s| s.share.as_ref()) {
            share.streamer.set_quality(quality);
        }
        cx.notify();
    }

    /// Opens before sharing, to pick the quality, and again while sharing, to change it.
    fn open_share_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let main = cx.entity();
        window.open_dialog(cx, move |dialog, window, cx| {
            let this = main.read(cx);
            let live = this.session.as_ref().is_some_and(|s| s.share.is_some());
            let Quality { height, fps } = this.quality;
            let muted = cx.theme().muted_foreground;
            let note = |text: SharedString| div().text_xs().text_color(muted).child(text);
            let choice = |quality: Quality, name: String, hint: &'static str| {
                let chosen = quality == this.quality;
                Button::new(SharedString::from(format!("{name} {hint}")))
                    .map(|button| if chosen { button.primary() } else { button.outline() })
                    .w(px(144.))
                    .h(px(56.))
                    .accessibility_label(format!("{name}, {hint}"))
                    .aria_selected(chosen)
                    .child(v_flex().items_center().child(name).child(div().text_xs().opacity(0.75).child(hint)))
                    .on_click(window.listener_for(&main, move |this, _, _, cx| this.set_quality(quality, cx)))
            };
            let sizes = [(720, "Slow internet"), (1080, "Recommended"), (1440, "For larger screens")]
                .map(|(height, hint)| choice(Quality { height, fps }, format!("{height}p"), hint));
            let rates = [(15, "Documents"), (30, "Everyday use"), (60, "Games and video")]
                .map(|(fps, hint)| choice(Quality { height, fps }, format!("{fps} FPS"), hint));
            let upload = this.quality.bitrate().div_ceil(1_000_000);
            dialog
                .w(px(480.))
                .bg(cx.theme().popover)
                .title(if live { "Sharing options" } else { "Share your screen" })
                .child(
                    v_flex()
                        .pt_3()
                        .gap_5()
                        .text_sm()
                        .child(v_flex().gap_2().child("Resolution").child(h_flex().gap_2().children(sizes)))
                        .child(v_flex().gap_2().child("Frames per second").child(h_flex().gap_2().children(rates)))
                        .child(
                            h_flex()
                                .justify_between()
                                .child(v_flex().child("Share your computer's sound").child(note(
                                    "Discord is always left out. Leave out other apps in Settings.".into(),
                                )))
                                .child(
                                    Switch::new("sound")
                                        .checked(this.share_sound.load(Relaxed))
                                        .accessibility_label("Share your computer's sound")
                                        .on_change(window.listener_for(&main, |this, on: &bool, _, cx| {
                                            this.share_sound.store(*on, Relaxed);
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(note(format!("Uses about {upload} Mbps of internet for each friend watching.").into())),
                )
                .footer(if live {
                    DialogFooter::new().child(
                        Button::new("done").primary().label("Done").on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                } else {
                    DialogFooter::new()
                        .child(
                            Button::new("cancel")
                                .outline()
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("choose")
                                .primary()
                                .icon(Icon::from(IconName::ScreenShare))
                                .label("Choose screen or window")
                                .on_click(window.listener_for(&main, |this, _, window, cx| {
                                    window.close_dialog(cx);
                                    this.choose_screen(window, cx);
                                })),
                        )
                })
        });
    }

    fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let has_image = self.pip.is_none() && self.session.as_ref().is_some_and(|s| s.image.is_some());
        if window.is_fullscreen() || has_image {
            if !window.is_fullscreen() {
                window.push_notification(Notification::info("Press Esc to exit full screen."), cx);
            }
            window.toggle_fullscreen();
            cx.notify();
        }
    }

    /// Moves the friend's screen to a small window that stays on top of the others, or back.
    fn toggle_pip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pip) = self.pip {
            pip.update(cx, |_, window, _| window.remove_window()).ok();
            return;
        }
        let Some(image) = self.session.as_ref().and_then(|s| s.image.as_ref()) else { return };
        let picture = image.size(0).map(|side| i32::from(side) as f32);
        let scale = (480. / picture.width).min(360. / picture.height);
        let corner = window.display(cx).map_or(window.bounds(), |display| display.visible_bounds()).bottom_right();
        let margin = point(px(MARGIN), px(MARGIN));
        let small = picture.map(|side| px(side * scale));
        let bounds = Bounds::from_anchor_and_size(Anchor::BottomRight, corner - margin, small);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(240.), px(135.))),
            focus: false,
            // It is hardly ever the active window, and GPUI would show it at only 30 FPS.
            inactive_frame_interval: None,
            app_id: Some("can-you-see-my-screen".into()),
            window_decorations: Some(WindowDecorations::Client),
            ..TitleBar::window_options()
        };
        let main = cx.entity();
        let pip = cx.open_window(options, |window, cx| cx.new(|cx| Pip::new(main, window, cx)));
        cx.spawn_in(window, async move |this, cx| {
            let pip = pip.await;
            this.update_in(cx, |this, window, cx| {
                match pip {
                    Ok(pip) => this.pip = Some(pip),
                    Err(error) => {
                        let text = format!("Couldn't open Picture in Picture: {error:#}");
                        window.push_notification(Notification::error(text), cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ------------------------------------------------------------ drawing

    fn render_home(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy.is_some();
        let muted = cx.theme().muted_foreground;
        let label = |text: &'static str| div().text_sm().text_color(muted).child(text);
        v_flex().flex_1().items_center().justify_center().p_6().child(
            v_flex()
                .w(px(360.))
                .gap_6()
                // In a short window, the fields need the space more than the logo.
                .when(window.viewport_size().height >= px(700.), |view| {
                    view.child(img(self.logo.clone()).w(px(128.)).h(px(113.)))
                })
                .child(
                    v_flex()
                        .gap_1()
                        .child(div().text_2xl().font_weight(gpui::FontWeight::SEMIBOLD).child("Can you see my screen?"))
                        .child(label("Share your screen and sound with friends. Discord's sound is left out.")),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .child(label("Your name"))
                        .child(Input::new(&self.name).large().aria_label("Your name")),
                )
                .child(
                    Button::new("create")
                        .primary()
                        .large()
                        .w_full()
                        .label("Create room")
                        .loading(self.busy == Some(Busy::Creating))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| this.create(window, cx))),
                )
                .child(
                    v_flex()
                        .gap_2()
                        .pt_6()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .child(label("Or join a friend's room"))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(Input::new(&self.code).large().aria_label("Room code")))
                                .child(
                                    Button::new("join")
                                        .outline()
                                        .large()
                                        .label("Join")
                                        .loading(self.busy == Some(Busy::Joining))
                                        .disabled(busy)
                                        .on_click(cx.listener(|this, _, window, cx| this.join(window, cx))),
                                ),
                        ),
                )
                // The fixed height keeps the screen from jumping when an error shows up.
                .child(div().h(px(48.)).text_sm().text_color(cx.theme().danger).children(self.error.clone()))
                .child(div().text_xs().text_color(muted).child(concat!("Version ", env!("CARGO_PKG_VERSION")))),
        )
    }

    /// Only outside a room, because updating restarts the app.
    fn render_update(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let updating = matches!(self.busy, Some(Busy::Updating(_)));
        let tag = self.new_version.as_ref().filter(|_| self.session.is_none() && !updating)?;
        Some(
            Button::new("update")
                .primary()
                .xsmall()
                .label(format!("Update to {tag}"))
                .tooltip("Downloads the new version and restarts the app")
                .disabled(self.busy.is_some())
                .on_click(cx.listener(|this, _, _, cx| this.update_app(cx))),
        )
    }

    /// Takes the place of the home screen, so that nobody wonders whether the click worked.
    fn render_updating(&self, percent: u8, cx: &mut Context<Self>) -> impl IntoElement {
        let tag = self.new_version.as_deref().unwrap_or_default();
        let status = match percent {
            0 => "Connecting…",
            100 => "Installing…",
            _ => "Downloading…",
        };
        v_flex().flex_1().items_center().justify_center().p_6().child(
            v_flex()
                .w(px(360.))
                .gap_6()
                .child(img(self.logo.clone()).w(px(128.)).h(px(113.)))
                .child(div().text_2xl().font_weight(gpui::FontWeight::SEMIBOLD).child(format!("Updating to {tag}")))
                .child(
                    v_flex()
                        .gap_2()
                        .text_sm()
                        .child(h_flex().justify_between().child(status).child(format!("{percent}%")))
                        .child(
                            Progress::new("progress")
                                .value(percent.into())
                                .color(cx.theme().primary)
                                .loading(matches!(percent, 0 | 100))
                                .accessibility_label("Update progress"),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("The app restarts by itself when it's done."),
                ),
        )
    }

    fn render_sidebar(&self, session: &Session, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let peers: Vec<_> =
            session.peers.iter().map(|peer| self.render_peer(session, peer, cx).into_any_element()).collect();
        let label = |text: SharedString| div().text_xs().text_color(muted).child(text);
        v_flex()
            .w(px(232.))
            .h_full()
            .flex_none()
            .p_4()
            .gap_6()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                v_flex().gap_1().child(label("Room code".into())).child(
                    h_flex()
                        .justify_between()
                        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(session.room.code.clone()))
                        .child(Clipboard::new("copy").value(session.room.code.clone()).tooltip("Copy code")),
                ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_1()
                    .child(label(format!("In the room: {}", session.peers.len()).into()))
                    .child(v_flex().id("peers").gap_1().overflow_y_scroll().children(peers)),
            )
            .child(
                v_flex()
                    .gap_2()
                    .when(session.share.is_some(), |view| {
                        let Quality { height, fps } = self.quality;
                        let sound = if self.share_sound.load(Relaxed) { "" } else { ", no sound" };
                        view.child(
                            Button::new("options")
                                .outline()
                                .w_full()
                                .icon(Icon::from(IconName::Settings2))
                                .label(format!("{height}p, {fps} FPS{sound}"))
                                .tooltip("Change how you share")
                                .on_click(cx.listener(|this, _, window, cx| this.open_share_options(window, cx))),
                        )
                        .child(
                            Button::new("change")
                                .outline()
                                .w_full()
                                .icon(Icon::from(IconName::ArrowLeftRight))
                                .label("Change screen")
                                .tooltip("Share another screen or window without stopping")
                                .loading(session.picker.is_some())
                                .on_click(cx.listener(|this, _, window, cx| this.choose_screen(window, cx))),
                        )
                    })
                    .child(if session.share.is_some() {
                        Button::new("stop")
                            .danger()
                            .w_full()
                            .icon(Icon::from(IconName::ScreenShareOff))
                            .label("Stop sharing")
                            .on_click(cx.listener(|this, _, _, cx| this.stop_sharing(cx)))
                    } else {
                        Button::new("share")
                            .primary()
                            .w_full()
                            .icon(Icon::from(IconName::ScreenShare))
                            .label("Share screen")
                            .loading(session.picker.is_some())
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.session.as_ref().is_some_and(|s| s.picker.is_none()) {
                                    this.open_share_options(window, cx)
                                }
                            }))
                    })
                    .child(
                        Button::new("leave")
                            .ghost()
                            .w_full()
                            .label(if session.you == 0 { "Close room" } else { "Leave room" })
                            .on_click(cx.listener(|this, _, window, cx| this.leave(window, cx))),
                    ),
            )
    }

    fn render_peer(&self, session: &Session, peer: &Peer, cx: &mut Context<Self>) -> impl IntoElement {
        let id = peer.id;
        let is_you = id == session.you;
        let watching = session.watching == Some(id);
        let can_watch = peer.sharing && !is_you && !watching;
        h_flex()
            .id(("peer", id))
            .px_2()
            .py_1p5()
            .gap_2()
            .border_1()
            .border_color(gpui::transparent_black())
            .rounded(cx.theme().radius)
            .when(watching, |row| row.bg(cx.theme().accent))
            .when(can_watch, |row| {
                row.cursor_pointer()
                    .tab_index(0)
                    .role(gpui::Role::Button)
                    .aria_label(format!("Watch {}", peer.name))
                    .focus_visible(|row| row.border_color(cx.theme().ring))
                    .hover(|row| row.bg(cx.theme().accent))
                    .on_click(cx.listener(move |this, _, window, cx| this.watch(Some(id), window, cx)))
            })
            .child(div().flex_1().min_w_0().text_sm().truncate().child(if is_you {
                format!("{} (you)", peer.name)
            } else {
                peer.name.clone()
            }))
            .when(peer.sharing, |row| {
                row.child(
                    div().px_1p5().rounded_sm().bg(gpui::rgb(0xd92d20)).text_xs().text_color(white()).child("Live"),
                )
            })
    }

    fn render_stage(&self, session: &Session, fullscreen: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(peer) = session.watched() else {
            let alone = session.peers.len() < 2;
            let (title, text) = match session.share {
                Some(_) if alone => {
                    ("Your screen is live", "Nobody has joined yet. Send the room code to your friends.")
                }
                Some(_) => {
                    ("Your screen is live", "Your friends click your name to watch. Discord's sound is left out.")
                }
                _ if alone => ("Waiting for your friends", "Send them the room code so they can join."),
                _ if session.peers.iter().any(|p| p.sharing) => {
                    ("A friend is sharing", "Click the name marked Live to start watching.")
                }
                _ => ("Nobody is sharing", "When someone starts, click their name to watch."),
            };
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::from(IconName::Monitor).size_10().text_color(cx.theme().muted_foreground))
                .child(div().text_lg().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                .child(div().text_sm().text_color(cx.theme().muted_foreground).child(text));
        };
        let screen = div()
            .id("screen")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(black())
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                if event.click_count() == 2 {
                    this.toggle_fullscreen(window, cx);
                }
            }))
            .map(|screen| match &session.image {
                // Out of the layout, or a picture taller than the space would push past it instead of shrinking.
                Some(image) if self.pip.is_none() => {
                    screen.child(img(image.clone()).absolute().size_full().object_fit(ObjectFit::Contain))
                }
                image => screen
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(white().opacity(0.6))
                    .child(if image.is_some() { "Playing in Picture in Picture" } else { "Loading the screen…" }),
            });
        v_flex().size_full().child(screen).when(!fullscreen, |stage| {
            stage.child(
                h_flex()
                    .flex_none()
                    .h(px(48.))
                    .px_4()
                    .gap_3()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(format!("{}'s screen", peer.name)))
                    .child(Icon::from(IconName::Volume2).small().text_color(cx.theme().muted_foreground))
                    .child(div().w(px(120.)).child(Slider::new(&self.volume_slider).accessibility_label("Volume")))
                    .child(
                        Button::new("pip")
                            .ghost()
                            .icon(Icon::from(IconName::PictureInPicture2))
                            .tooltip(if self.pip.is_some() {
                                "Bring back to this window"
                            } else {
                                "Picture in Picture"
                            })
                            .accessibility_label("Picture in Picture")
                            .aria_selected(self.pip.is_some())
                            .on_click(cx.listener(|this, click: &ClickEvent, window, cx| {
                                // The second click of a double click would close it, or open another.
                                if click.click_count() == 1 {
                                    this.toggle_pip(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("fullscreen")
                            .ghost()
                            .icon(Icon::from(IconName::Maximize))
                            .tooltip("Full screen (F11)")
                            .accessibility_label("Full screen")
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_fullscreen(window, cx))),
                    )
                    .child(
                        Button::new("stop-watching")
                            .danger()
                            .icon(Icon::from(IconName::EyeOff))
                            .label("Stop watching")
                            .on_click(cx.listener(|this, _, window, cx| this.watch(None, window, cx))),
                    ),
            )
        })
    }
}

impl Render for Main {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fullscreen = window.is_fullscreen() && self.session.as_ref().is_some_and(|s| s.watching.is_some());
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .key_context("Room")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &ToggleFullscreen, window, cx| this.toggle_fullscreen(window, cx)))
            .on_action(cx.listener(|this, _: &ExitFullscreen, window, cx| {
                if window.is_fullscreen() {
                    this.toggle_fullscreen(window, cx);
                }
            }))
            .when(!fullscreen, |view| {
                view.child(
                    TitleBar::new().child(
                        h_flex()
                            .gap_2()
                            // Otherwise Windows starts moving the window on the press, and the click never comes.
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                Button::new("settings")
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::from(IconName::Settings))
                                    .label("Settings")
                                    .tooltip("Choose which apps your friends hear")
                                    .on_click(|_, window, cx| settings::open(window, cx)),
                            )
                            .children(self.render_update(cx)),
                    ),
                )
            })
            .map(|view| match (&self.session, self.busy) {
                (None, Some(Busy::Updating(percent))) => view.child(self.render_updating(percent, cx)),
                (None, _) => view.child(self.render_home(window, cx)),
                (Some(session), _) => view.child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .items_stretch()
                        .when(!fullscreen, |row| row.child(self.render_sidebar(session, cx)))
                        .child(div().flex_1().min_w_0().h_full().child(self.render_stage(session, fullscreen, cx))),
                ),
            })
    }
}

/// Picture in Picture: the friend's screen in a small window of its own, which closes when there is nothing to watch.
struct Pip {
    main: Entity<Main>,
}

impl Pip {
    fn new(main: Entity<Main>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        window.set_window_title("Picture in Picture");
        if let Err(error) = keep_on_top(window) {
            eprintln!("Couldn't keep Picture in Picture on top: {error:#}");
        }
        cx.observe_in(&main, window, |_, main, window, cx| {
            if main.read(cx).session.as_ref().is_some_and(|s| s.watching.is_some()) {
                cx.notify();
            } else {
                window.remove_window();
            }
        })
        .detach();
        cx.on_release(|this, cx| {
            this.main.update(cx, |main, cx| {
                main.pip = None;
                cx.notify();
            })
        })
        .detach();
        Self { main }
    }
}

impl Render for Pip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let session = self.main.read(cx).session.as_ref();
        let image = session.and_then(|s| s.image.clone());
        let title = session.and_then(|s| s.watched()).map(|peer| format!("{}'s screen", peer.name));
        window_border().shadow_size(px(0.)).child(
            div()
                .relative()
                .size_full()
                .bg(black())
                .font_family(cx.theme().font_family.clone())
                .text_sm()
                .children(image.map(|image| img(image).absolute().size_full().object_fit(ObjectFit::Contain)))
                .child(
                    v_flex()
                        .absolute()
                        .size_full()
                        .when(window.is_window_hovered(), |view| view.child(TitleBar::new().children(title)))
                        // The whole picture moves the window: Windows uses the control area, Linux the event.
                        .child(div().flex_1().window_control_area(WindowControlArea::Drag).on_mouse_move(
                            |event, window, _| {
                                if event.dragging() {
                                    window.start_window_move();
                                }
                            },
                        )),
                ),
        )
    }
}

pub fn init(cx: &mut App) {
    cx.bind_keys([
        gpui::KeyBinding::new("f11", ToggleFullscreen, Some("Room")),
        gpui::KeyBinding::new("escape", ExitFullscreen, Some("Room")),
    ]);
}
