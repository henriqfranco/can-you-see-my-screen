//! Linux: the screen comes through the system's portal (GNOME, KDE and others) and the sound, straight from PipeWire.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    future::pending,
    os::fd::OwnedFd,
    pin::pin,
    rc::Rc,
    thread,
};

use anyhow::{Context as _, Result, bail};
use ashpd::desktop::{
    PersistMode, ResponseError,
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
};
use futures_util::StreamExt as _;
use pipewire::{
    self as pw,
    client::{Client, ClientChangeMask, ClientListener},
    context::ContextRc,
    core::CoreRc,
    link::Link,
    main_loop::MainLoopRc,
    node::{Node, NodeChangeMask, NodeListener},
    properties::properties,
    registry::GlobalObject,
    spa::{
        self,
        buffer::{ChunkFlags, DataType, meta::MetaVideoCrop},
        param::{
            ParamType,
            audio::{AudioFormat, AudioInfoRaw},
            format::{FormatProperties, MediaSubtype, MediaType},
            video::{VideoFormat, VideoInfoRaw},
        },
        pod::{ChoiceValue, Object, Pod, Property, Value, serialize::PodSerializer},
        utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes, dict::DictRef},
    },
    stream::{StreamFlags, StreamRc, StreamState},
    types::ObjectType,
};
use tokio::sync::{mpsc, oneshot};

use super::{App, Event, TICK, app_name, is_always_out, is_blocked};
use crate::{
    audio::{AudioInput, RATE},
    room::RT,
    video::{FrameInput, RawFrame},
};

/// A screen capture in progress. Stops when dropped.
pub struct Capture {
    _video: Stop,
    _session: oneshot::Sender<()>,
}

/// A sound capture in progress. Stops when dropped.
pub type Sound = Stop;

/// Ends a PipeWire loop when dropped.
pub struct Stop(pw::channel::Sender<()>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.send(()).ok();
    }
}

/// Opens the system's screen picker. Returns `None` if the person cancels.
pub async fn start(video: FrameInput, events: mpsc::UnboundedSender<Event>) -> Result<Option<Capture>> {
    let portal = Screencast::new().await.context("this system doesn't offer screen sharing")?;
    let session = portal.create_session(Default::default()).await?;
    let options = SelectSourcesOptions::default()
        .set_cursor_mode(CursorMode::EMBEDDED)
        .set_sources(SourceType::MONITOR | SourceType::WINDOW)
        .set_multiple(false)
        .set_persist_mode(PersistMode::DoNot);
    portal.select_sources(&session, options).await?.response()?;
    let streams = match portal.start(&session, None, Default::default()).await?.response() {
        Err(ashpd::Error::Response(ResponseError::Cancelled)) => return Ok(None),
        other => other?,
    };
    let node = streams.streams().first().context("no screen was chosen")?.pipe_wire_node_id();
    let fd = portal.open_pipe_wire_remote(&session, Default::default()).await?;

    let (keep_open, dropped) = oneshot::channel::<()>();
    let session_events = events.clone();
    RT.spawn(async move {
        // Only the portal tells when the person stops with the system's button or closes the shared
        // window; PipeWire just pauses.
        let stopped = async {
            match session.receive_closed().await {
                Ok(closed) => _ = pin!(closed).next().await,
                Err(_) => pending().await,
            }
        };
        tokio::select! {
            _ = dropped => { session.close().await.ok(); }
            _ = stopped => { session_events.send(Event::Ended(Ok(()))).ok(); }
        }
    });

    let _video = run_loop(
        move |main_loop| capture_video(main_loop, fd, node, video),
        move |result| {
            events.send(Event::Ended(result)).ok();
        },
    );
    Ok(Some(Capture { _video, _session: keep_open }))
}

/// A screen without sound is still worth sharing, so a failure here doesn't end the share.
pub fn start_sound(mut audio: AudioInput, events: mpsc::UnboundedSender<Event>) -> Sound {
    run_loop(
        move |main_loop| capture_audio(main_loop, Mixer::default(), move |samples| audio.push(samples), |_| {}),
        move |result| {
            if let Err(error) = result {
                eprintln!("sound capture: {error:#}");
                events.send(Event::NoSound).ok();
            }
        },
    )
}

/// Reports the apps with sound open and how loud each one is, until dropped.
pub fn watch_apps(apps: mpsc::UnboundedSender<Vec<App>>) -> Sound {
    run_loop(
        move |main_loop| {
            let levels = Rc::new(RefCell::new([0_f32; METERS]));
            let heard = levels.clone();
            capture_audio(
                main_loop,
                Mixer { meters: vec![None; METERS], ..Default::default() },
                move |samples| {
                    let mut levels = heard.borrow_mut();
                    for frame in samples.as_chunks::<METERS>().0 {
                        levels.iter_mut().zip(frame).for_each(|(level, sample)| *level = level.max(sample.abs()));
                    }
                },
                move |mixer| {
                    let mut levels = levels.borrow_mut();
                    let measured = mixer.meters.iter().zip(levels.iter());
                    apps.send(measured.filter_map(|(node, level)| mixer.app((*node)?, *level)).collect()).ok();
                    // Fades instead of dropping to zero, in case the next sound arrives a little late.
                    levels.iter_mut().for_each(|level| *level *= 0.5);
                },
            )
        },
        |result| {
            if let Err(error) = result {
                eprintln!("measuring the apps' sound: {error:#}");
            }
        },
    )
}

fn run_loop(
    body: impl FnOnce(&MainLoopRc) -> Result<()> + Send + 'static,
    done: impl FnOnce(Result<()>) + Send + 'static,
) -> Stop {
    let (tx, rx) = pw::channel::channel();
    thread::spawn(move || {
        pw::init();
        done(MainLoopRc::new(None).map_err(anyhow::Error::from).and_then(|main_loop| {
            let quit = main_loop.clone();
            let _stop = rx.attach(main_loop.loop_(), move |()| quit.quit());
            body(&main_loop)
        }));
    });
    Stop(tx)
}

fn pod(object: Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
        .expect("pod in memory")
        .0
        .into_inner()
}

// ---------------------------------------------------------------- video

fn capture_video(main_loop: &MainLoopRc, fd: OwnedFd, node: u32, mut video: FrameInput) -> Result<()> {
    let context = ContextRc::new(main_loop, None)?;
    let core = context.connect_fd_rc(fd, None)?;
    let stream = StreamRc::new(
        core,
        "can-you-see-my-screen",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let started = Rc::new(Cell::new(false));
    let (quit, running) = (main_loop.clone(), started.clone());
    let _listener = stream
        .add_local_listener_with_user_data(VideoInfoRaw::default())
        .state_changed(move |_, _, _, new| match new {
            StreamState::Streaming => running.set(true),
            StreamState::Error(_) | StreamState::Unconnected => quit.quit(),
            _ => {}
        })
        .param_changed(|stream, format, id, param| {
            let Some(param) = param.filter(|_| id == ParamType::Format.as_raw()) else { return };
            if format.parse(param).is_err() {
                return;
            }
            let memory = (1 << DataType::MemPtr.as_raw()) | (1 << DataType::MemFd.as_raw());
            let buffers = pod(Object {
                type_: SpaTypes::ObjectParamBuffers.as_raw(),
                id: ParamType::Buffers.as_raw(),
                properties: vec![Property::new(
                    spa::sys::SPA_PARAM_BUFFERS_dataType,
                    Value::Choice(ChoiceValue::Int(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Flags { default: memory, flags: vec![] },
                    ))),
                )],
            });
            let crop = pod(Object {
                type_: SpaTypes::ObjectParamMeta.as_raw(),
                id: ParamType::Meta.as_raw(),
                properties: vec![
                    Property::new(spa::sys::SPA_PARAM_META_type, Value::Id(Id(spa::sys::SPA_META_VideoCrop))),
                    Property::new(
                        spa::sys::SPA_PARAM_META_size,
                        Value::Int(size_of::<spa::sys::spa_meta_region>() as i32),
                    ),
                ],
            });
            let mut params = [Pod::from_bytes(&buffers).unwrap(), Pod::from_bytes(&crop).unwrap()];
            stream.update_params(&mut params).ok();
        })
        .process(move |stream, format| {
            let mut newest = None;
            while let Some(buffer) = stream.dequeue_buffer() {
                newest = Some(buffer);
            }
            let Some(mut buffer) = newest else { return };
            // A window may take up only part of the picture.
            let crop = buffer
                .find_meta::<MetaVideoCrop>()
                .map(|m| m.meta_region())
                .filter(|r| r.is_valid())
                .map(|r| (r.position().x.max(0) as u32, r.position().y.max(0) as u32, r.size()));
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            let chunk = data.chunk();
            if chunk.size() == 0 || chunk.flags().contains(ChunkFlags::CORRUPTED) || chunk.stride() <= 0 {
                return;
            }
            let (offset, stride) = (chunk.offset() as usize, chunk.stride() as u32);
            let full = format.size();
            let (x, y, size) = crop
                .filter(|(x, y, size)| x + size.width <= full.width && y + size.height <= full.height)
                .unwrap_or((0, 0, full));
            let start = offset + y as usize * stride as usize + x as usize * 4;
            let Some(pixels) = data.data().and_then(|d| d.get(start..)) else { return };
            let rgba = matches!(format.format(), VideoFormat::RGBx | VideoFormat::RGBA);
            video.push(RawFrame { data: pixels, width: size.width, height: size.height, stride, rgba });
        })
        .register()?;

    let format = pod(spa::pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle { width: 1920, height: 1080 },
            Rectangle { width: 1, height: 1 },
            Rectangle { width: 16384, height: 16384 }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 60, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 60, denom: 1 }
        ),
    ));
    stream.connect(
        Direction::Input,
        Some(node),
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut [Pod::from_bytes(&format).unwrap()],
    )?;
    main_loop.run();
    // Stopping through the system may also look like an error; it is only a failure if the screen never came.
    if !started.get() {
        bail!("PipeWire closed the connection before the screen arrived");
    }
    Ok(())
}

// ---------------------------------------------------------------- sound

/// What PipeWire tells about whoever plays a sound. The client's information completes the node's.
#[derive(Default, Clone)]
struct Identity {
    client: Option<u32>,
    pid: Option<u32>,
    names: Vec<String>,
}

impl Identity {
    fn read(props: &DictRef) -> Self {
        let number = |key| props.get(key).and_then(|v| v.parse().ok());
        Self {
            client: number("client.id"),
            pid: number("application.process.id"),
            names: ["application.process.binary", "application.name", "node.name", "pipewire.access.portal.app_id"]
                .iter()
                .filter_map(|key| props.get(key).map(String::from))
                .collect(),
        }
    }
}

struct Port {
    node: u32,
    output: bool,
    channel: String,
}

/// How many players the settings screen can measure at the same time.
const METERS: usize = 32;

/// Keeps the sound of every allowed program, and only those, linked to our capture.
#[derive(Default)]
struct Mixer {
    own_node: Option<u32>,
    players: HashMap<u32, Identity>,
    clients: HashMap<u32, Identity>,
    ports: HashMap<u32, Port>,
    links: HashMap<(u32, u32), Link>,
    /// To measure every program instead of mixing the allowed ones: the player on each channel of our capture.
    meters: Vec<Option<u32>>,
}

impl Mixer {
    /// The process and every name of whoever plays through a node, starting with the program's own file.
    fn who(&self, node: u32) -> Option<(Option<u32>, Vec<&str>)> {
        let player = self.players.get(&node)?;
        let client = player.client.and_then(|id| self.clients.get(&id))?;
        Some((player.pid.or(client.pid), client.names.iter().chain(&player.names).map(String::as_str).collect()))
    }

    /// When in doubt about who it is, does not capture: a missing sound is better than leaking Discord.
    fn allowed(&self, node: u32) -> bool {
        self.who(node).is_some_and(|(pid, names)| {
            pid.is_some_and(|pid| pid != std::process::id()) && !names.into_iter().any(is_blocked)
        })
    }

    fn app(&self, node: u32, level: f32) -> Option<App> {
        let (pid, names) = self.who(node)?;
        // Under Wine every program has the same file; the name it gives itself tells them apart.
        let name = names.iter().find(|name| !name.starts_with("wine"))?;
        let always_out =
            pid.is_none_or(|pid| pid == std::process::id()) || names.iter().any(|name| is_always_out(name));
        Some(App { name: app_name(name).into(), always_out, level })
    }

    fn wants(&self, output: &Port, input: &Port) -> bool {
        if self.meters.is_empty() {
            return self.allowed(output.node) && feeds(&output.channel, &input.channel);
        }
        let meter = self.meters.iter().position(|node| *node == Some(output.node));
        meter.is_some_and(|meter| input.channel == format!("AUX{meter}"))
    }

    fn assign_meters(&mut self) {
        for meter in &mut self.meters {
            meter.take_if(|node| !self.players.contains_key(node));
        }
        for &node in self.players.keys() {
            if !self.meters.contains(&Some(node))
                && let Some(free) = self.meters.iter_mut().find(|meter| meter.is_none())
            {
                *free = Some(node);
            }
        }
    }

    fn connect(&mut self, core: &CoreRc) {
        let Some(own) = self.own_node else { return };
        let mut missing = Vec::new();
        for (&from, output) in self.ports.iter().filter(|(_, p)| p.output && self.players.contains_key(&p.node)) {
            for (&to, input) in self.ports.iter().filter(|(_, p)| !p.output && p.node == own) {
                if self.wants(output, input) && !self.links.contains_key(&(from, to)) {
                    missing.push((output.node, from, to));
                }
            }
        }
        for (node, from, to) in missing {
            let properties = properties! {
                "link.output.node" => node.to_string(),
                "link.output.port" => from.to_string(),
                "link.input.node" => own.to_string(),
                "link.input.port" => to.to_string(),
            };
            if let Ok(link) = core.create_object::<Link>("link-factory", &properties) {
                self.links.insert((from, to), link);
            }
        }
    }

    /// Unlinks whoever is no longer allowed: the name may arrive after the sound, or the person may leave it out.
    fn refresh(&mut self, core: &CoreRc) {
        self.assign_meters();
        let keep: Vec<_> = self
            .links
            .keys()
            .copied()
            .filter(|(from, to)| {
                self.ports.get(from).zip(self.ports.get(to)).is_some_and(|(output, input)| self.wants(output, input))
            })
            .collect();
        self.links.retain(|key, _| keep.contains(key));
        self.connect(core);
    }
}

/// Brings any channel layout down to stereo.
fn feeds(output: &str, input: &str) -> bool {
    match output {
        "FL" | "SL" | "RL" => input == "FL",
        "FR" | "SR" | "RR" => input == "FR",
        "LFE" => false,
        _ => true,
    }
}

#[allow(dead_code)] // kept only so that they go on receiving events
enum Watched {
    Node(NodeListener, Node),
    Client(ClientListener, Client),
}

/// `heard` gets the samples: in stereo or, when measuring, with one channel for each meter.
fn capture_audio(
    main_loop: &MainLoopRc,
    mixer: Mixer,
    mut heard: impl FnMut(&[f32]) + 'static,
    on_tick: impl Fn(&Mixer) + 'static,
) -> Result<()> {
    let context = ContextRc::new(main_loop, None)?;
    let core = context.connect_rc(None)?;
    let channels = match mixer.meters.len() {
        0 => vec![spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR],
        meters => (0..meters as u32).map(|meter| spa::sys::SPA_AUDIO_CHANNEL_AUX0 + meter).collect(),
    };
    let mixer = Rc::new(RefCell::new(mixer));

    let stream = StreamRc::new(
        core.clone(),
        "can-you-see-my-screen",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Production",
            // Links are made here, program by program; the system must not link the microphone.
            "node.autoconnect" => "false",
        },
    )?;
    let (own_mixer, own_core, quit) = (mixer.clone(), core.clone(), main_loop.clone());
    let _listener = stream
        .add_local_listener::<()>()
        .state_changed(move |stream, _, _, new| {
            if matches!(new, StreamState::Paused | StreamState::Streaming) {
                let mut mixer = own_mixer.borrow_mut();
                mixer.own_node = Some(stream.node_id());
                mixer.connect(&own_core);
            } else if matches!(new, StreamState::Error(_) | StreamState::Unconnected) {
                quit.quit();
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
            let Some(bytes) = data.data().and_then(|d| d.get(offset..offset + size)) else { return };
            let samples: Vec<f32> = bytes.as_chunks().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            heard(&samples);
        })
        .register()?;

    let registry = core.get_registry_rc()?;
    let watched = Rc::new(RefCell::new(HashMap::<u32, Watched>::new()));
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let (registry, watched, mixer, core) = (registry.downgrade(), watched.clone(), mixer.clone(), core.clone());
            move |global: &GlobalObject<&DictRef>| {
                let (Some(registry), Some(props)) = (registry.upgrade(), global.props) else { return };
                let id = global.id;
                match global.type_ {
                    ObjectType::Node if props.get("media.class") == Some("Stream/Output/Audio") => {
                        let Ok(node) = registry.bind::<Node, _>(global) else { return };
                        let (mixer, core) = (mixer.clone(), core.clone());
                        let listener = node
                            .add_listener_local()
                            .info(move |info| {
                                // Partial updates (a state change alone, for example) arrive without the properties.
                                if let Some(props) =
                                    info.props().filter(|_| info.change_mask().contains(NodeChangeMask::PROPS))
                                {
                                    let mut mixer = mixer.borrow_mut();
                                    mixer.players.insert(id, Identity::read(props));
                                    mixer.refresh(&core);
                                }
                            })
                            .register();
                        watched.borrow_mut().insert(id, Watched::Node(listener, node));
                    }
                    ObjectType::Client => {
                        let Ok(client) = registry.bind::<Client, _>(global) else { return };
                        let (mixer, core) = (mixer.clone(), core.clone());
                        let listener = client
                            .add_listener_local()
                            .info(move |info| {
                                if let Some(props) =
                                    info.props().filter(|_| info.change_mask().contains(ClientChangeMask::PROPS))
                                {
                                    let mut mixer = mixer.borrow_mut();
                                    mixer.clients.insert(id, Identity::read(props));
                                    mixer.refresh(&core);
                                }
                            })
                            .register();
                        watched.borrow_mut().insert(id, Watched::Client(listener, client));
                    }
                    ObjectType::Port => {
                        let Some(node) = props.get("node.id").and_then(|v| v.parse().ok()) else { return };
                        let port = Port {
                            node,
                            output: props.get("port.direction") == Some("out"),
                            channel: props.get("audio.channel").unwrap_or("MONO").to_string(),
                        };
                        let mut mixer = mixer.borrow_mut();
                        mixer.ports.insert(id, port);
                        mixer.connect(&core);
                    }
                    _ => {}
                }
            }
        })
        .global_remove({
            let (watched, mixer) = (watched.clone(), mixer.clone());
            move |id| {
                watched.borrow_mut().remove(&id);
                let mut mixer = mixer.borrow_mut();
                mixer.players.remove(&id);
                mixer.clients.remove(&id);
                mixer.ports.remove(&id);
                mixer.links.retain(|(from, to), _| *from != id && *to != id);
            }
        })
        .register();

    let (ticking_mixer, ticking_core) = (mixer.clone(), core.clone());
    let timer = main_loop.loop_().add_timer(move |_| {
        let mut mixer = ticking_mixer.borrow_mut();
        mixer.refresh(&ticking_core);
        on_tick(&mixer);
    });
    timer.update_timer(Some(TICK), Some(TICK)).into_result()?;

    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(channels.len() as u32);
    let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[..channels.len()].copy_from_slice(&channels);
    info.set_position(position);
    let format = pod(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    });
    stream.connect(Direction::Input, None, StreamFlags::MAP_BUFFERS, &mut [Pod::from_bytes(&format).unwrap()])?;
    main_loop.run();
    if matches!(stream.state(), StreamState::Error(_) | StreamState::Unconnected) {
        bail!("PipeWire refused the capture or closed the connection");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(client: Option<u32>, pid: Option<u32>, name: &str) -> Identity {
        Identity { client, pid, names: vec![name.into()] }
    }

    #[test]
    fn only_known_programs_are_captured() {
        let own = std::process::id();
        let mut mixer = Mixer::default();
        for (id, client) in [
            (1, identity(None, Some(own + 1), "zen")),
            (2, identity(None, Some(own + 2), "Discord")),
            (3, identity(None, Some(own), "renamed")),
            (4, identity(None, None, "")),
            (7, identity(None, Some(own + 3), "can-you-see-my-screen")), // a second copy
        ] {
            mixer.clients.insert(id, client);
            mixer.players.insert(id * 10, identity(Some(id), None, "stream"));
        }
        mixer.players.insert(50, identity(Some(1), None, "WEBRTC VoiceEngine"));
        mixer.players.insert(60, identity(Some(99), Some(own + 1), "client not known yet"));
        let allowed: Vec<u32> = [10, 20, 30, 40, 50, 60, 70].into_iter().filter(|n| mixer.allowed(*n)).collect();
        assert_eq!(allowed, [10]);
    }

    #[test]
    fn every_player_gets_a_meter_of_its_own() {
        let port = |node, channel: &str| Port { node, output: true, channel: channel.into() };
        let mut mixer = Mixer { meters: vec![None; 2], ..Default::default() };
        mixer
            .clients
            .insert(1, Identity { names: vec!["wine64-preloader".into(), "Game.exe".into()], ..Default::default() });
        mixer.players.insert(10, identity(Some(1), Some(7), "stream"));
        mixer.players.insert(20, identity(Some(1), None, "WEBRTC VoiceEngine"));
        mixer.assign_meters();
        let meter = mixer.meters.iter().position(|node| *node == Some(20)).unwrap();
        assert!(mixer.wants(&port(20, "FR"), &port(0, &format!("AUX{meter}"))));
        assert!(!mixer.wants(&port(20, "FR"), &port(0, &format!("AUX{}", 1 - meter))));
        let app = |node| mixer.app(node, 0.0).map(|app| (app.name, app.always_out)).unwrap();
        assert_eq!((app(10), app(20)), (("Game".into(), false), ("Game".into(), true)));

        mixer.players.remove(&10);
        mixer.players.insert(30, identity(None, None, "")); // takes the free meter; the others stay where they are
        mixer.assign_meters();
        assert_eq!((mixer.meters[meter], mixer.meters[1 - meter]), (Some(20), Some(30)));
    }

    #[test]
    fn any_layout_becomes_stereo() {
        assert!(feeds("FL", "FL") && !feeds("FL", "FR"));
        assert!(feeds("MONO", "FL") && feeds("MONO", "FR"));
        assert!(feeds("FC", "FL") && feeds("RR", "FR") && !feeds("LFE", "FL"));
    }
}
