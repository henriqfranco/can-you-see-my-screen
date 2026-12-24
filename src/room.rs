//! The room: its code, the peer-to-peer connection, and the distribution of video and sound.
//!
//! Whoever creates the room runs the `hub`. Each friend has a single connection, to the host, which
//! passes every stream on to whoever is watching it. The host's own app talks to the hub through the
//! same channels, so the rest of the app doesn't need to know who is hosting.

use std::{
    collections::BTreeMap,
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use bytes::{BufMut, Bytes, BytesMut};
use iroh::{
    Endpoint, SecretKey,
    endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, VarInt, presets},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    runtime::Runtime,
    sync::mpsc::{self, error::TrySendError},
    time::timeout,
};

const ALPN: &[u8] = b"can-you-see-my-screen/1";
/// Frames waiting per person before dropping; more than this turns into lag.
const VIDEO_QUEUE: usize = 8;
const MAX_FRAME: usize = 8 << 20;
const MAX_CONTROL: usize = 64 << 10;
const MAX_NAME: usize = 24;

pub static RT: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio runtime")
});

pub type Id = u32;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Peer {
    pub id: Id,
    pub name: String,
    pub sharing: bool,
}

/// From a friend to the host.
#[derive(Debug, Serialize, Deserialize)]
pub enum Up {
    Hello { name: String, code: String },
    Sharing(bool),
    Watch(Option<Id>),
    NeedKey,
}

/// From the host to a friend.
#[derive(Debug, Serialize, Deserialize)]
pub enum Down {
    Room {
        you: Id,
        peers: Vec<Peer>,
    },
    /// The sharer must send a key frame; `slow` also asks for less data.
    NeedKey {
        slow: bool,
    },
}

#[derive(Clone)]
pub struct VideoFrame {
    pub key: bool,
    pub data: Bytes,
}

/// What the app sends to the room.
#[derive(Clone)]
pub struct Outgoing {
    pub control: mpsc::UnboundedSender<Up>,
    pub video: mpsc::Sender<VideoFrame>,
    pub audio: mpsc::Sender<Bytes>,
}

/// What the app receives from the room. `control` closes when the room ends.
pub struct Incoming {
    pub control: mpsc::UnboundedReceiver<Down>,
    pub video: mpsc::Receiver<(Id, VideoFrame)>,
    pub audio: mpsc::Receiver<(Id, Bytes)>,
}

pub struct Room {
    pub code: String,
    pub out: Outgoing,
    endpoint: Endpoint,
}

impl Room {
    /// Tells the others and closes the connection.
    pub fn leave(self) -> tokio::task::JoinHandle<()> {
        RT.spawn(async move { self.endpoint.close().await })
    }
}

struct AppReceivers {
    control: mpsc::UnboundedReceiver<Up>,
    video: mpsc::Receiver<VideoFrame>,
    audio: mpsc::Receiver<Bytes>,
}

struct PeerOut {
    control: mpsc::UnboundedSender<Down>,
    video: mpsc::Sender<(Id, VideoFrame)>,
    audio: mpsc::Sender<(Id, Bytes)>,
}

fn app_channels() -> (Outgoing, AppReceivers) {
    let (control, control_rx) = mpsc::unbounded_channel();
    let (video, video_rx) = mpsc::channel(VIDEO_QUEUE);
    let (audio, audio_rx) = mpsc::channel(16);
    (Outgoing { control, video, audio }, AppReceivers { control: control_rx, video: video_rx, audio: audio_rx })
}

fn peer_channels() -> (PeerOut, Incoming) {
    let (control, control_rx) = mpsc::unbounded_channel();
    let (video, video_rx) = mpsc::channel(VIDEO_QUEUE);
    let (audio, audio_rx) = mpsc::channel(16);
    (PeerOut { control, video, audio }, Incoming { control: control_rx, video: video_rx, audio: audio_rx })
}

// ---------------------------------------------------------------- room code

/// No I, L, O or U, which are easy to mix up when reading a code aloud.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

fn new_code() -> String {
    let random = SecretKey::generate().to_bytes();
    let mut code = String::new();
    for (i, byte) in random[..12].iter().enumerate() {
        if i % 4 == 0 && i > 0 {
            code.push('-');
        }
        code.push(ALPHABET[(byte & 31) as usize] as char);
    }
    code
}

/// Accepts a code with or without dashes, in any case, and returns it as XXXX-XXXX-XXXX.
pub fn normalize_code(text: &str) -> Option<String> {
    let mut code = String::new();
    let mut count = 0;
    for c in text.chars().filter(|c| !c.is_whitespace() && *c != '-') {
        let c = match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        if !c.is_ascii() || !ALPHABET.contains(&(c as u8)) || count == 12 {
            return None;
        }
        if count % 4 == 0 && count > 0 {
            code.push('-');
        }
        code.push(c);
        count += 1;
    }
    (count == 12).then_some(code)
}

/// The code generates the host's key: whoever knows it knows whom to connect to, without a server of ours.
fn host_key(code: &str) -> SecretKey {
    SecretKey::from_bytes(&blake3::derive_key("can-you-see-my-screen 2026 room code", code.as_bytes()))
}

async fn bind(key: SecretKey) -> Result<Endpoint> {
    let transport = QuicTransportConfig::builder()
        // Short buffer: on a slow network, skipping frames is better than falling behind.
        .send_window(512 << 10)
        // If someone vanishes, the room notices in 10 s; the default would be 30 s of frozen picture.
        .max_idle_timeout(Some(VarInt::from_u32(10_000).into()))
        .keep_alive_interval(Duration::from_secs(3))
        .build();
    Ok(Endpoint::builder(presets::N0)
        .secret_key(key)
        .alpns(vec![ALPN.to_vec()])
        .transport_config(transport)
        .bind()
        .await?)
}

// ---------------------------------------------------------------- create and join

pub async fn create(name: String) -> Result<(Room, Incoming)> {
    let code = new_code();
    let endpoint = bind(host_key(&code)).await?;
    timeout(Duration::from_secs(20), endpoint.online()).await.context("No internet connection")?;

    let (hub_tx, hub_rx) = mpsc::channel(64);
    let (out, app) = app_channels();
    let (peer_out, incoming) = peer_channels();
    tokio::spawn(hub(hub_rx));
    hub_tx.send((0, In::Joined(clean_name(&name), peer_out))).await.ok();
    tokio::spawn(app_to_hub(app, hub_tx.clone()));
    tokio::spawn(accept_loop(endpoint.clone(), code.clone(), hub_tx));
    Ok((Room { code, out, endpoint }, incoming))
}

pub async fn join(code: String, name: String) -> Result<(Room, Incoming)> {
    let endpoint = bind(SecretKey::generate()).await?;
    let result = async {
        let conn = timeout(Duration::from_secs(20), endpoint.connect(host_key(&code).public(), ALPN))
            .await
            .ok()
            .and_then(Result::ok)
            .context("Room not found. Check the code, that the room is open, and that both apps are up to date.")?;
        let (mut send, recv) = conn.open_bi().await?;
        write_message(&mut send, &Up::Hello { name, code: code.clone() }).await?;
        let (out, app) = app_channels();
        let (peer_out, incoming) = peer_channels();
        tokio::spawn(guest(conn, send, recv, app, peer_out));
        anyhow::Ok((out, incoming))
    }
    .await;
    match result {
        Ok((out, incoming)) => Ok((Room { code, out, endpoint }, incoming)),
        Err(error) => {
            endpoint.close().await;
            Err(error)
        }
    }
}

async fn guest(conn: Connection, mut send: SendStream, mut recv: RecvStream, mut app: AppReceivers, to_app: PeerOut) {
    let (video_tx, video_rx) = mpsc::channel(1);
    tokio::select! {
        _ = async { while let Some(up) = app.control.recv().await { write_message(&mut send, &up).await? } anyhow::Ok(()) } => {}
        _ = async { while let Ok(down) = read_message(&mut recv).await { if to_app.control.send(down).is_err() { break } } } => {}
        _ = write_video(&conn, video_rx) => {}
        _ = async { while let Some(frame) = app.video.recv().await { if video_tx.send((0, frame)).await.is_err() { break } } } => {}
        _ = async { while let Some(data) = app.audio.recv().await { send_audio(&conn, 0, &data) } } => {}
        _ = read_video(&conn, |id, frame| { let tx = to_app.video.clone(); async move { tx.send((id, frame)).await.is_ok() } }) => {}
        _ = async { while let Ok((id, data)) = read_audio(&conn).await { to_app.audio.try_send((id, data)).ok(); } } => {}
    }
    conn.close(0u32.into(), b"");
}

// ---------------------------------------------------------------- host

enum In {
    Joined(String, PeerOut),
    Left,
    Up(Up),
    Video(VideoFrame),
    Audio(Bytes),
}

type HubSender = mpsc::Sender<(Id, In)>;

async fn app_to_hub(mut app: AppReceivers, hub: HubSender) {
    loop {
        let message = tokio::select! {
            Some(up) = app.control.recv() => In::Up(up),
            Some(frame) = app.video.recv() => In::Video(frame),
            Some(data) = app.audio.recv() => In::Audio(data),
            else => break,
        };
        if hub.send((0, message)).await.is_err() {
            break;
        }
    }
}

async fn accept_loop(endpoint: Endpoint, code: String, hub: HubSender) {
    let mut next_id: Id = 1;
    while let Some(incoming) = endpoint.accept().await {
        let id = next_id;
        next_id += 1;
        let (hub, code) = (hub.clone(), code.clone());
        tokio::spawn(async move {
            let Ok(conn) = incoming.await else { return };
            serve_guest(&conn, id, &code, &hub).await.ok();
            hub.send((id, In::Left)).await.ok();
            conn.close(0u32.into(), b"");
        });
    }
}

async fn serve_guest(conn: &Connection, id: Id, code: &str, hub: &HubSender) -> Result<()> {
    let (mut send, mut recv) = timeout(Duration::from_secs(10), conn.accept_bi()).await??;
    let hello = timeout(Duration::from_secs(10), read_message(&mut recv)).await??;
    // The public relays know the room's address; only the code proves this is a friend.
    let Up::Hello { name, code: theirs } = hello else { bail!("expected Hello") };
    if theirs != code {
        bail!("wrong code");
    }
    let (peer_out, mut out) = peer_channels();
    hub.send((id, In::Joined(clean_name(&name), peer_out))).await?;
    let (video_tx, video_rx) = mpsc::channel(1);
    tokio::select! {
        r = async { while let Some(down) = out.control.recv().await { write_message(&mut send, &down).await? } anyhow::Ok(()) } => r,
        r = async { loop { hub.send((id, In::Up(read_message(&mut recv).await?))).await? } } => r,
        r = write_video(conn, video_rx) => r,
        r = async { while let Some(frame) = out.video.recv().await { video_tx.send(frame).await? } anyhow::Ok(()) } => r,
        _ = async { while let Some((from, data)) = out.audio.recv().await { send_audio(conn, from, &data) } } => Ok(()),
        r = read_video(conn, |_, frame| async move { hub.send((id, In::Video(frame))).await.is_ok() }) => r,
        r = async { loop { let (_, data) = read_audio(conn).await?; hub.send((id, In::Audio(data))).await? } } => r,
    }
}

struct Member {
    name: String,
    sharing: bool,
    watching: Option<Id>,
    out: PeerOut,
    /// Missed frames: receives again only from the next key frame on.
    needs_key: bool,
    last_drop: Option<Instant>,
}

async fn hub(mut rx: mpsc::Receiver<(Id, In)>) {
    let mut members: BTreeMap<Id, Member> = BTreeMap::new();
    while let Some((from, message)) = rx.recv().await {
        match message {
            In::Joined(name, out) => {
                members.insert(
                    from,
                    Member { name, sharing: false, watching: None, out, needs_key: true, last_drop: None },
                );
                announce(&members);
            }
            In::Left => {
                if members.remove(&from).is_some() {
                    announce(&members);
                }
            }
            In::Up(Up::Sharing(sharing)) => {
                if let Some(member) = members.get_mut(&from) {
                    member.sharing = sharing;
                    announce(&members);
                }
            }
            In::Up(Up::Watch(target)) => {
                if let Some(member) = members.get_mut(&from) {
                    member.watching = target;
                    member.needs_key = true;
                    ask_key(&members, target, false);
                }
            }
            In::Up(Up::NeedKey) => {
                if let Some(member) = members.get_mut(&from) {
                    member.needs_key = true;
                    ask_key(&members, member_target(&members, from), false);
                }
            }
            In::Up(Up::Hello { .. }) => {}
            In::Video(frame) => {
                let mut dropped = false;
                let (mut watchers, mut slow) = (0, 0);
                for member in members.values_mut().filter(|m| m.watching == Some(from)) {
                    watchers += 1;
                    if !member.needs_key || frame.key {
                        member.needs_key = match member.out.video.try_send((from, frame.clone())) {
                            Ok(()) => false,
                            Err(TrySendError::Closed(_)) => continue,
                            Err(TrySendError::Full(_)) => {
                                member.last_drop = Some(Instant::now());
                                dropped = true;
                                true
                            }
                        };
                    }
                    slow += member.last_drop.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) as u32;
                }
                if dropped {
                    // One person on a bad network doesn't lower the quality for everyone.
                    ask_key(&members, Some(from), slow * 2 >= watchers);
                }
            }
            In::Audio(data) => {
                for member in members.values().filter(|m| m.watching == Some(from)) {
                    member.out.audio.try_send((from, data.clone())).ok();
                }
            }
        }
    }
}

fn member_target(members: &BTreeMap<Id, Member>, id: Id) -> Option<Id> {
    members.get(&id).and_then(|m| m.watching)
}

fn ask_key(members: &BTreeMap<Id, Member>, sharer: Option<Id>, slow: bool) {
    if let Some(member) = sharer.and_then(|id| members.get(&id)) {
        member.out.control.send(Down::NeedKey { slow }).ok();
    }
}

fn announce(members: &BTreeMap<Id, Member>) {
    let peers: Vec<Peer> =
        members.iter().map(|(&id, m)| Peer { id, name: m.name.clone(), sharing: m.sharing }).collect();
    for (&you, member) in members {
        member.out.control.send(Down::Room { you, peers: peers.clone() }).ok();
    }
}

fn clean_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(MAX_NAME).collect();
    let name = name.trim();
    if name.is_empty() { "Unnamed".into() } else { name.into() }
}

// ---------------------------------------------------------------- wire format

async fn write_message(send: &mut SendStream, message: &impl Serialize) -> Result<()> {
    let body = postcard::to_stdvec(message)?;
    let mut buf = BytesMut::with_capacity(body.len() + 4);
    buf.put_u32(body.len() as u32);
    buf.put_slice(&body);
    send.write_chunk(buf.freeze()).await?;
    Ok(())
}

async fn read_message<T: DeserializeOwned>(recv: &mut RecvStream) -> Result<T> {
    let len = read_u32(recv).await? as usize;
    if len > MAX_CONTROL {
        bail!("message too large");
    }
    let mut body = vec![0; len];
    recv.read_exact(&mut body).await?;
    Ok(postcard::from_bytes(&body)?)
}

async fn read_u32(recv: &mut RecvStream) -> Result<u32> {
    let mut buf = [0; 4];
    recv.read_exact(&mut buf).await?;
    Ok(u32::from_be_bytes(buf))
}

/// One QUIC stream per watched screen: when switching, whatever is left of the previous one is discarded.
async fn write_video(conn: &Connection, mut rx: mpsc::Receiver<(Id, VideoFrame)>) -> Result<()> {
    let mut current: Option<(Id, SendStream)> = None;
    while let Some((from, frame)) = rx.recv().await {
        if current.as_ref().is_none_or(|(id, _)| *id != from) {
            if let Some((_, mut old)) = current.take() {
                old.reset(0u32.into()).ok();
            }
            let mut stream = conn.open_uni().await?;
            stream.write_all(&from.to_be_bytes()).await?;
            current = Some((from, stream));
        }
        let (_, stream) = current.as_mut().unwrap();
        let mut header = [0; 5];
        header[..4].copy_from_slice(&(frame.data.len() as u32).to_be_bytes());
        header[4] = frame.key as u8;
        stream.write_all(&header).await?;
        stream.write_chunk(frame.data).await?;
    }
    Ok(())
}

async fn read_video<F: Future<Output = bool>>(conn: &Connection, deliver: impl Fn(Id, VideoFrame) -> F) -> Result<()> {
    let mut stream = conn.accept_uni().await?;
    loop {
        let one = async {
            let from = read_u32(&mut stream).await?;
            loop {
                let len = read_u32(&mut stream).await? as usize;
                if len > MAX_FRAME {
                    bail!("frame too large");
                }
                let mut key = [0];
                stream.read_exact(&mut key).await?;
                let mut data = vec![0; len];
                stream.read_exact(&mut data).await?;
                if !deliver(from, VideoFrame { key: key[0] != 0, data: data.into() }).await {
                    return Ok(());
                }
            }
        };
        // A new stream replaces the current one; a stream that ends just waits for the next.
        stream = tokio::select! {
            next = conn.accept_uni() => next?,
            _ = one => conn.accept_uni().await?,
        };
    }
}

fn send_audio(conn: &Connection, from: Id, data: &[u8]) {
    let mut buf = BytesMut::with_capacity(4 + data.len());
    buf.put_u32(from);
    buf.put_slice(data);
    conn.send_datagram(buf.freeze()).ok();
}

async fn read_audio(conn: &Connection) -> Result<(Id, Bytes)> {
    loop {
        let mut data = conn.read_datagram().await?;
        if data.len() > 4 {
            let from = data.split_to(4);
            return Ok((u32::from_be_bytes(from[..].try_into().unwrap()), data));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_survives_how_people_type_it() {
        let code = new_code();
        assert_eq!(normalize_code(&code), Some(code.clone()));
        assert_eq!(normalize_code(&format!(" {} ", code.to_lowercase().replace('-', ""))), Some(code));
        assert_eq!(normalize_code("oil0-0000-0000"), Some("0110-0000-0000".into()));
        assert_eq!(normalize_code("ABCD-EFGH"), None);
        assert_eq!(normalize_code("ABCD-EFGH-JKMN-P"), None);
        assert_eq!(normalize_code("ABCD-EFGH-JKM\u{e7}"), None);
    }

    fn frame(key: bool) -> VideoFrame {
        VideoFrame { key, data: Bytes::from_static(b"x") }
    }

    /// Whoever falls behind stops receiving until the next key frame, and the sharer is told.
    #[tokio::test]
    async fn slow_viewer_resumes_only_on_a_key_frame() {
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(hub(rx));
        let (sharer, mut sharer_in) = peer_channels();
        let (viewer, mut viewer_in) = peer_channels();
        tx.send((0, In::Joined("a".into(), sharer))).await.unwrap();
        tx.send((1, In::Joined("b".into(), viewer))).await.unwrap();
        tx.send((1, In::Up(Up::Watch(Some(0))))).await.unwrap();
        tx.send((0, In::Video(frame(false)))).await.unwrap(); // before the first key frame: dropped
        tx.send((0, In::Video(frame(true)))).await.unwrap();
        for _ in 0..VIDEO_QUEUE {
            tx.send((0, In::Video(frame(false)))).await.unwrap(); // the last one does not fit in the queue
        }
        let slow = loop {
            if let Down::NeedKey { slow: true } = sharer_in.control.recv().await.unwrap() {
                break true;
            }
        };
        assert!(slow);
        assert!(viewer_in.video.recv().await.unwrap().1.key);
        for _ in 1..VIDEO_QUEUE {
            assert!(!viewer_in.video.recv().await.unwrap().1.key);
        }
        tx.send((0, In::Video(frame(false)))).await.unwrap();
        tx.send((0, In::Video(frame(true)))).await.unwrap();
        assert!(viewer_in.video.recv().await.unwrap().1.key);
    }

    /// Needs internet: uses iroh's public servers, like the real app.
    #[tokio::test]
    #[ignore]
    async fn friend_joins_by_code_and_watches() {
        let (host, mut host_in) = create("Ana".into()).await.unwrap();
        let (friend, mut friend_in) = join(host.code.clone(), "  Zoë\n ".into()).await.unwrap();
        let peers = loop {
            if let Down::Room { you: 1, peers } = friend_in.control.recv().await.unwrap() {
                break peers;
            }
        };
        assert_eq!(peers.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Ana", "Zoë"]);

        // Both ways: the friend watches the host and vice versa.
        for (sharer, sharer_id, viewer, viewer_in) in
            [(&host, 0, &friend, &mut friend_in), (&friend, 1, &host, &mut host_in)]
        {
            viewer.out.control.send(Up::Watch(Some(sharer_id))).unwrap();
            let big = Bytes::from(vec![7u8; 300_000]);
            let (from, got) = loop {
                sharer.out.video.try_send(VideoFrame { key: true, data: big.clone() }).ok();
                sharer.out.audio.try_send(Bytes::from_static(b"sound")).ok();
                if let Ok(Some(got)) = timeout(Duration::from_millis(200), viewer_in.video.recv()).await {
                    break got;
                }
            };
            assert_eq!((from, got.data), (sharer_id, big));
            assert_eq!(viewer_in.audio.recv().await.unwrap(), (sharer_id, Bytes::from_static(b"sound")));
        }

        host.leave().await.unwrap();
        while friend_in.control.recv().await.is_some() {} // the room closes for the friend
        assert!(join("0000-0000-0000".into(), "x".into()).await.is_err());
    }
}
