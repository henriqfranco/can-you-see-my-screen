//! Video: from the captured picture to H.264, and from H.264 to the picture in the window.

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use fast_image_resize as fr;
use gpui::RenderImage;
use openh264::{
    OpenH264API,
    decoder::Decoder,
    encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, RateControlMode, UsageType},
    formats::YUVSource,
};
use tokio::sync::{
    mpsc::{self, error::TrySendError},
    watch,
};
use yuv::{
    YuvChromaSubsampling, YuvConversionMode, YuvPlanarImage, YuvPlanarImageMut, YuvRange, YuvStandardMatrix,
    bgra_to_yuv420, rgba_to_yuv420, yuv420_to_bgra,
};

use crate::{
    capture::Event,
    room::{Id, Up, VideoFrame},
};

const MAX_FPS: u32 = 60;
const MIN_BITRATE: u32 = 1_500_000;

/// What the person picks before sharing, and can change while sharing.
#[derive(Clone, Copy, PartialEq)]
pub struct Quality {
    pub height: u32,
    pub fps: u32,
}

impl Default for Quality {
    fn default() -> Self {
        Self { height: 1080, fps: MAX_FPS }
    }
}

impl Quality {
    /// What the encoder aims for: 10 Mbps for 1080p at 60 fps. Half the pixels need more than half the bits to look as good.
    pub fn bitrate(self) -> u32 {
        let load = (self.height as f64 / 1080.0).powi(2) * self.fps as f64 / 60.0;
        (load.powf(0.75) * 10_000_000.0) as u32
    }
}

/// A picture as the system hands it over, without copying: 4 bytes per pixel.
pub struct RawFrame<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub rgba: bool,
}

struct Yuv(YuvPlanarImageMut<'static, u8>);

impl YUVSource for Yuv {
    fn dimensions(&self) -> (usize, usize) {
        (self.0.width as usize, self.0.height as usize)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.0.y_stride as usize, self.0.u_stride as usize, self.0.v_stride as usize)
    }
    fn y(&self) -> &[u8] {
        self.0.y_plane.borrow()
    }
    fn u(&self) -> &[u8] {
        self.0.u_plane.borrow()
    }
    fn v(&self) -> &[u8] {
        self.0.v_plane.borrow()
    }
}

/// The largest size up to the chosen one with the same proportions, always even, as H.264 requires.
fn fit(width: u32, height: u32, max_height: u32) -> (u32, u32) {
    let max_width = max_height as f64 * 16.0 / 9.0;
    let scale = (max_width / width as f64).min(max_height as f64 / height as f64).min(1.0);
    let even = |n: u32| (((n as f64 * scale).round() as u32) & !1).max(16);
    (even(width), even(height))
}

/// Says whether it is time for another frame at this rate.
fn on_time(due: &mut Instant, fps: u32) -> bool {
    let now = Instant::now();
    // 2 ms of slack: without it, the jitter of a 60 Hz screen would lose frames.
    if now + Duration::from_millis(2) < *due {
        return false;
    }
    *due = (*due + Duration::from_secs(1) / fps).max(now);
    true
}

/// Only the newest frame matters; one that was not encoded in time is replaced.
#[derive(Default)]
struct Latest {
    frame: Option<Yuv>,
    /// Time to send it: a frame above the chosen rate waits here, and still goes out if the screen stops changing.
    send: bool,
    /// When the input it came from was created.
    source: Option<Instant>,
}

#[derive(Default)]
struct Shared {
    quality: Mutex<Quality>,
    latest: Mutex<Latest>,
    ready: Condvar,
    need_key: AtomicBool,
    slow: AtomicBool,
    stop: AtomicBool,
}

/// Takes captured pictures and sends them encoded. Stops when dropped.
pub struct Streamer(Arc<Shared>);

impl Streamer {
    pub fn start(quality: Quality, out: mpsc::Sender<VideoFrame>, events: mpsc::UnboundedSender<Event>) -> Self {
        let shared = Arc::new(Shared { quality: Mutex::new(quality), ..Default::default() });
        let for_thread = shared.clone();
        thread::spawn(move || {
            if let Err(error) = encode_loop(&for_thread, out) {
                events.send(Event::Ended(Err(error.context("the video encoder failed")))).ok();
            }
        });
        Self(shared)
    }

    pub fn set_quality(&self, quality: Quality) {
        *self.0.quality.lock().unwrap() = quality;
    }

    pub fn need_key(&self, slow: bool) {
        self.0.need_key.store(true, Relaxed);
        self.0.slow.fetch_or(slow, Relaxed);
    }

    /// Each input replaces the previous one, which goes on working until the new one's first frame.
    pub fn input(&self) -> FrameInput {
        let now = Instant::now();
        FrameInput {
            shared: self.0.clone(),
            created: now,
            capture_due: now,
            send_due: now,
            resizer: fr::Resizer::new(),
        }
    }
}

impl Drop for Streamer {
    fn drop(&mut self) {
        self.0.stop.store(true, Relaxed);
    }
}

/// Lives on the capture thread: limits the rate, scales down to the chosen size and converts.
pub struct FrameInput {
    shared: Arc<Shared>,
    created: Instant,
    capture_due: Instant,
    send_due: Instant,
    resizer: fr::Resizer,
}

impl FrameInput {
    pub fn push(&mut self, frame: RawFrame) {
        if !on_time(&mut self.capture_due, MAX_FPS) {
            return;
        }
        let quality = *self.shared.quality.lock().unwrap();
        match self.convert(frame, quality.height) {
            Ok(yuv) => {
                let send = on_time(&mut self.send_due, quality.fps);
                let mut latest = self.shared.latest.lock().unwrap();
                if latest.source > Some(self.created) {
                    return;
                }
                *latest = Latest { frame: Some(yuv), send: latest.send || send, source: Some(self.created) };
                if send {
                    self.shared.ready.notify_one();
                }
            }
            Err(error) => eprintln!("frame skipped: {error:#}"),
        }
    }

    fn convert(&mut self, frame: RawFrame, max_height: u32) -> Result<Yuv> {
        let (width, height) = fit(frame.width, frame.height, max_height);
        let (mut pixels, mut stride) = (frame.data, frame.stride);
        let mut scaled = fr::images::Image::new(1, 1, fr::PixelType::U8x4);
        if (width, height) != (frame.width & !1, frame.height & !1) {
            let packed;
            let row = frame.width as usize * 4;
            let source = if frame.stride as usize == row {
                frame.data.get(..row * frame.height as usize).context("incomplete frame")?
            } else {
                packed = frame
                    .data
                    .chunks(frame.stride as usize)
                    .take(frame.height as usize)
                    .map(|line| line.get(..row))
                    .collect::<Option<Vec<_>>>()
                    .context("incomplete frame")?
                    .concat();
                &packed
            };
            let source = fr::images::ImageRef::new(frame.width, frame.height, source, fr::PixelType::U8x4)?;
            scaled = fr::images::Image::new(width, height, fr::PixelType::U8x4);
            let options = fr::ResizeOptions::new()
                .resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Bilinear))
                .use_alpha(false);
            self.resizer.resize(&source, &mut scaled, &options)?;
            stride = width * 4;
        }
        if scaled.width() > 1 {
            pixels = scaled.buffer();
        }
        let mut yuv = YuvPlanarImageMut::alloc(width, height, YuvChromaSubsampling::Yuv420);
        let convert = if frame.rgba { rgba_to_yuv420 } else { bgra_to_yuv420 };
        convert(&mut yuv, pixels, stride, YuvRange::Limited, YuvStandardMatrix::Bt709, YuvConversionMode::Balanced)?;
        Ok(Yuv(yuv))
    }
}

// shortcut: encodes on the CPU (~4.5 ms per 1080p frame on a current PC); use the graphics card
// (VAAPI, NVENC, AMF) when it slows down someone's games.
fn new_encoder(quality: Quality) -> Result<Encoder> {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(quality.bitrate()))
        .max_frame_rate(FrameRate::from_hz(quality.fps as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::CameraVideoRealTime)
        .complexity(Complexity::Low)
        .num_threads(1)
        .scene_change_detect(false)
        .background_detection(false)
        .adaptive_quantization(false);
    Ok(Encoder::with_api_config(OpenH264API::from_source(), config)?)
}

fn set_bitrate(encoder: &mut Encoder, bitrate: u32) {
    use openh264_sys2::{ENCODER_OPTION_BITRATE, SBitrateInfo, SPATIAL_LAYER_ALL};
    let mut info = SBitrateInfo { iLayer: SPATIAL_LAYER_ALL, iBitrate: bitrate as i32 };
    // SAFETY: the option expects an SBitrateInfo and only reads it during the call.
    unsafe { encoder.raw_api().set_option(ENCODER_OPTION_BITRATE, (&raw mut info).cast()) };
}

fn encode_loop(shared: &Shared, out: mpsc::Sender<VideoFrame>) -> Result<()> {
    let mut quality = *shared.quality.lock().unwrap();
    let mut encoder = new_encoder(quality)?;
    let mut size = (0, 0);
    let mut current: Option<Yuv> = None;
    let mut bitrate = quality.bitrate();
    let mut bitrate_changed = Instant::now();
    let mut last_key = Instant::now();
    let mut waiting_key = true;
    shared.need_key.store(true, Relaxed);

    while !shared.stop.load(Relaxed) {
        // A still screen produces no frames: repeating the last one sharpens it and serves whoever just joined.
        let (mut latest, _) = shared
            .ready
            .wait_timeout_while(shared.latest.lock().unwrap(), Duration::from_millis(100), |latest| !latest.send)
            .unwrap();
        latest.send = false;
        if let Some(frame) = latest.frame.take() {
            current = Some(frame);
        }
        drop(latest);
        let Some(frame) = &current else { continue };

        let wanted = *shared.quality.lock().unwrap();
        if size != frame.dimensions() || quality != wanted {
            if quality != wanted {
                quality = wanted;
                bitrate = quality.bitrate();
            }
            size = frame.dimensions();
            encoder = new_encoder(quality)?;
            encoder.encode(frame)?; // the encoder only accepts settings after its first frame
            set_bitrate(&mut encoder, bitrate);
            shared.need_key.store(true, Relaxed);
            last_key = Instant::now() - Duration::from_secs(1);
        }
        let since_change = bitrate_changed.elapsed();
        if shared.slow.swap(false, Relaxed) && since_change > Duration::from_secs(1) {
            bitrate = (bitrate * 7 / 10).max(MIN_BITRATE);
            set_bitrate(&mut encoder, bitrate);
            bitrate_changed = Instant::now();
        } else if bitrate < quality.bitrate() && since_change > Duration::from_secs(5) {
            bitrate = (bitrate * 23 / 20).min(quality.bitrate());
            set_bitrate(&mut encoder, bitrate);
            bitrate_changed = Instant::now();
        }
        // Key frames are large; at most two per second, however many people ask.
        if last_key.elapsed() > Duration::from_millis(500) && shared.need_key.swap(false, Relaxed) {
            encoder.force_intra_frame();
            last_key = Instant::now();
        }

        let encoded = encoder.encode(frame)?;
        let key = matches!(encoded.frame_type(), FrameType::IDR);
        let data = encoded.to_vec();
        if data.is_empty() || (waiting_key && !key) {
            continue;
        }
        waiting_key = match out.try_send(VideoFrame { key, data: data.into() }) {
            Ok(()) => false,
            Err(TrySendError::Closed(_)) => break,
            Err(TrySendError::Full(_)) => {
                shared.need_key.store(true, Relaxed);
                shared.slow.store(true, Relaxed);
                true
            }
        };
    }
    Ok(())
}

/// Decodes what arrives from the room and always publishes the most recent picture.
pub fn start_decoder(
    mut frames: mpsc::Receiver<(Id, VideoFrame)>,
    control: mpsc::UnboundedSender<Up>,
) -> watch::Receiver<Option<(Id, Arc<RenderImage>)>> {
    let (tx, rx) = watch::channel(None);
    thread::spawn(move || {
        let mut decoder: Option<(Id, Decoder)> = None;
        while let Some((from, frame)) = frames.blocking_recv() {
            if decoder.as_ref().is_none_or(|(id, _)| *id != from) {
                if !frame.key {
                    continue;
                }
                decoder = Decoder::new().ok().map(|d| (from, d));
            }
            let Some((_, active)) = &mut decoder else { continue };
            match decode(active, &frame.data) {
                Ok(Some(image)) => {
                    tx.send_replace(Some((from, image)));
                }
                Ok(None) => {}
                Err(_) => {
                    decoder = None;
                    control.send(Up::NeedKey).ok();
                }
            }
        }
    });
    rx
}

fn decode(decoder: &mut Decoder, data: &[u8]) -> Result<Option<Arc<RenderImage>>> {
    let Some(yuv) = decoder.decode(data)? else { return Ok(None) };
    let (width, height) = yuv.dimensions();
    let (y_stride, u_stride, v_stride) = yuv.strides();
    let planes = YuvPlanarImage {
        y_plane: yuv.y(),
        y_stride: y_stride as u32,
        u_plane: yuv.u(),
        u_stride: u_stride as u32,
        v_plane: yuv.v(),
        v_stride: v_stride as u32,
        width: width as u32,
        height: height as u32,
    };
    let mut bgra = vec![0; width * height * 4];
    yuv420_to_bgra(&planes, &mut bgra, width as u32 * 4, YuvRange::Limited, YuvStandardMatrix::Bt709)?;
    let buffer = image::RgbaImage::from_raw(width as u32, height as u32, bgra).context("unexpected size")?;
    Ok(Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_the_chosen_size_keeping_proportion() {
        assert_eq!(fit(1920, 1080, 1080), (1920, 1080));
        assert_eq!(fit(2560, 1440, 1080), (1920, 1080));
        assert_eq!(fit(3440, 1440, 1080), (1920, 804));
        assert_eq!(fit(1080, 1920, 1080), (608, 1080));
        assert_eq!(fit(801, 601, 1080), (800, 600));
        assert_eq!(fit(3840, 2160, 720), (1280, 720));
        assert_eq!(fit(1920, 1080, 1440), (1920, 1080)); // never enlarged
    }

    /// At 15 fps, most frames of a 60 Hz screen are left out, but never the last one before it goes still.
    #[test]
    fn keeps_the_chosen_rate_and_the_last_frame() {
        let (tx, mut rx) = mpsc::channel(100);
        let streamer = Streamer::start(Quality { height: 1080, fps: 15 }, tx, mpsc::unbounded_channel().0);
        let mut input = streamer.input();
        let mut push = |gray: u8| {
            input.push(RawFrame { data: &[gray; 64 * 64 * 4], width: 64, height: 64, stride: 256, rgba: false });
        };
        for _ in 0..60 {
            push(40);
            thread::sleep(Duration::from_millis(17));
        }
        push(200);
        thread::sleep(Duration::from_millis(250));
        drop(streamer);
        let (mut decoder, mut sent, mut gray) = (Decoder::new().unwrap(), 0, 0);
        while let Some(frame) = rx.blocking_recv() {
            if let Some(image) = decode(&mut decoder, &frame.data).unwrap() {
                (sent, gray) = (sent + 1, image.as_bytes(0).unwrap()[0]);
            }
        }
        assert!((12..=22).contains(&sent), "{sent} frames in about 1.3 s");
        assert!(gray.abs_diff(200) < 12, "the last frame was lost: {gray}");
    }

    /// Changing screens: the old one stays until the new one's first frame, and never comes back after it.
    #[test]
    fn a_new_screen_replaces_the_old_one() {
        let (tx, mut rx) = mpsc::channel(100);
        let streamer = Streamer::start(Quality::default(), tx, mpsc::unbounded_channel().0);
        let (mut old, mut new) = (streamer.input(), streamer.input());
        let mut decoder = Decoder::new().unwrap();
        let mut shown_after = |input: &mut FrameInput, gray: u8| {
            thread::sleep(Duration::from_millis(20));
            input.push(RawFrame { data: &[gray; 64 * 64 * 4], width: 64, height: 64, stride: 256, rgba: false });
            thread::sleep(Duration::from_millis(250));
            let mut shown = 0;
            while let Ok(frame) = rx.try_recv() {
                if let Some(image) = decode(&mut decoder, &frame.data).unwrap() {
                    shown = image.as_bytes(0).unwrap()[0];
                }
            }
            shown
        };
        assert!(shown_after(&mut old, 40).abs_diff(40) < 12);
        assert!(shown_after(&mut new, 200).abs_diff(200) < 12);
        assert!(shown_after(&mut old, 40).abs_diff(200) < 12, "the old screen came back");
    }

    #[test]
    fn quality_changes_while_sharing() {
        let (tx, mut rx) = mpsc::channel(8);
        let streamer = Streamer::start(Quality::default(), tx, mpsc::unbounded_channel().0);
        let mut input = streamer.input();
        let data = vec![90; 2560 * 1440 * 4];
        let mut decoder = Decoder::new().unwrap();
        for (height, width) in [(1080, 1920), (720, 1280), (1440, 2560)] {
            streamer.set_quality(Quality { height, fps: 30 });
            thread::sleep(Duration::from_millis(40));
            input.push(RawFrame { data: &data, width: 2560, height: 1440, stride: 2560 * 4, rgba: false });
            let arrived = std::iter::from_fn(|| rx.blocking_recv())
                .take(20)
                .filter_map(|frame| decode(&mut decoder, &frame.data).unwrap())
                .any(|image| (image.size(0).width.0, image.size(0).height.0) == (width, height as i32));
            assert!(arrived, "{height}p never arrived");
        }
    }

    /// A 1440p capture whose rows are wider than the picture: colors and size arrive right on the other side.
    #[test]
    fn picture_survives_the_trip() {
        let (tx, mut rx) = mpsc::channel(8);
        let streamer = Streamer::start(Quality::default(), tx, mpsc::unbounded_channel().0);
        let (width, height, stride) = (2560u32, 1440u32, 2560 * 4 + 64);
        let mut data = vec![0u8; (stride * height) as usize];
        for line in data.chunks_mut(stride as usize) {
            for (x, pixel) in line[..width as usize * 4].chunks_mut(4).enumerate() {
                // left half blue, right half red (BGRA)
                pixel.copy_from_slice(if x < 1280 { &[220, 30, 30, 255] } else { &[30, 30, 220, 255] });
            }
        }
        streamer.input().push(RawFrame { data: &data, width, height, stride, rgba: false });
        let frame = rx.blocking_recv().unwrap();
        assert!(frame.key);
        let image = decode(&mut Decoder::new().unwrap(), &frame.data).unwrap().unwrap();
        assert_eq!((image.size(0).width.0, image.size(0).height.0), (1920, 1080));
        let pixels = image.as_bytes(0).unwrap();
        let at = |x: usize| &pixels[(540 * 1920 + x) * 4..][..3];
        let near = |a: &[u8], b: [u8; 3]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) < 12);
        assert!(near(at(400), [220, 30, 30]), "{:?}", at(400));
        assert!(near(at(1500), [30, 30, 220]), "{:?}", at(1500));
        // Still screen: a key frame request is served without a new capture.
        streamer.need_key(false);
        while !rx.blocking_recv().unwrap().key {}
    }
}
