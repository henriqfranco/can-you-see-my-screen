//! Windows: the screen comes from Windows Graphics Capture and the sound, from WASAPI, one program at a time.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use tokio::sync::{mpsc, oneshot};
use wasapi::{
    AudioClient, Device, DeviceEnumerator, Direction, SampleType, SessionState, StreamMode, WaveFormat, initialize_mta,
};
use windows::Win32::{
    Foundation::{CloseHandle, LPARAM, WPARAM},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
        },
        Threading::GetCurrentThreadId,
    },
    UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT},
};
use windows_capture::{
    capture::{Context, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::InternalCaptureControl,
    graphics_capture_picker::{Error as PickerError, GraphicsCapturePicker},
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
        SecondaryWindowSettings, Settings,
    },
};

use super::{Event, Process, trees_to_capture};
use crate::{
    audio::{AudioInput, Buffer, RATE},
    video::{FrameInput, RawFrame},
};

/// A screen capture in progress, by its thread. Stops when dropped.
pub struct Capture(u32);

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: only posts a message; if the thread is already gone, the call just fails.
        unsafe { PostThreadMessageW(self.0, WM_QUIT, WPARAM(0), LPARAM(0)) }.ok();
    }
}

/// A sound capture in progress. Stops when dropped.
pub struct Sound(Arc<AtomicBool>);

impl Drop for Sound {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

/// Opens Windows' screen picker. Returns `None` if the person cancels.
pub async fn start(video: FrameInput, events: mpsc::UnboundedSender<Event>) -> Result<Option<Capture>> {
    let (picked, choice) = oneshot::channel();
    thread::spawn(move || {
        let item = match GraphicsCapturePicker::pick_item() {
            Ok(Some(item)) => item,
            Ok(None) | Err(PickerError::Canceled) => return drop(picked.send(Ok(None))),
            Err(error) => return drop(picked.send(Err(anyhow!("{error}")))),
        };
        // SAFETY: only reads the id of the current thread.
        picked.send(Ok(Some(unsafe { GetCurrentThreadId() }))).ok();
        let settings = Settings::new(
            item,
            CursorCaptureSettings::Default,
            DrawBorderSettings::Default,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            video,
        );
        events.send(Event::Ended(Screen::start(settings).map_err(|error| anyhow!("{error}")))).ok();
    });
    Ok(choice.await??.map(Capture))
}

/// A screen without sound is still worth sharing, so a failure here doesn't end the share.
pub fn start_sound(audio: AudioInput, events: mpsc::UnboundedSender<Event>) -> Sound {
    let sound = Sound(Default::default());
    let stop = sound.0.clone();
    thread::spawn(move || {
        if let Err(error) = capture_audio(audio, &stop, &events) {
            eprintln!("sound capture: {error:#}");
            events.send(Event::NoSound).ok();
        }
    });
    sound
}

struct Screen(FrameInput);

impl GraphicsCaptureApiHandler for Screen {
    type Flags = FrameInput;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(context: Context<FrameInput>) -> Result<Self, Self::Error> {
        Ok(Self(context.flags))
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame, _: InternalCaptureControl) -> Result<(), Self::Error> {
        let mut buffer = frame.buffer()?;
        let (width, height, stride) = (buffer.width(), buffer.height(), buffer.row_pitch());
        self.0.push(RawFrame { data: buffer.as_raw_buffer(), width, height, stride, rgba: false });
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        // SAFETY: ends this capture's own message loop when the shared window closes.
        unsafe { windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0) };
        Ok(())
    }
}

// ---------------------------------------------------------------- sound

type Failure = Box<dyn std::error::Error>;

struct Source {
    buffer: Arc<Mutex<Buffer>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

/// Keeps track of who is playing sound, captures every allowed program and mixes them all.
fn capture_audio(mut audio: AudioInput, stop: &AtomicBool, events: &mpsc::UnboundedSender<Event>) -> Result<()> {
    initialize_mta().ok()?;
    let mut sources: HashMap<u32, Source> = HashMap::new();
    let mut last_scan: Option<Instant> = None;
    let started = Instant::now();
    let mut sent: u64 = 0;
    while !stop.load(Relaxed) {
        if last_scan.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            last_scan = Some(Instant::now());
            // The audio service can fail for a moment; the next round tries again.
            let playing = playing_processes().unwrap_or_default();
            let wanted = trees_to_capture(&playing, &processes()?, std::process::id());
            sources.retain(|pid, _| wanted.contains(pid));
            for pid in wanted {
                sources.entry(pid).or_insert_with(|| start_source(pid, events.clone()));
            }
        }
        thread::sleep(Duration::from_millis(10));
        let due = started.elapsed().as_millis() as u64 * RATE as u64 / 1000;
        let mut mix = vec![0.0; (due - sent) as usize * 2];
        sent = due;
        let mut one = mix.clone();
        for source in sources.values() {
            source.buffer.lock().unwrap().fill(&mut one, 1.0);
            mix.iter_mut().zip(&one).for_each(|(total, sample)| *total += sample);
        }
        mix.iter_mut().for_each(|sample| *sample = sample.clamp(-1.0, 1.0));
        audio.push(&mix);
    }
    Ok(())
}

fn start_source(pid: u32, events: mpsc::UnboundedSender<Event>) -> Source {
    let source = Source { buffer: Default::default(), stop: Default::default() };
    let (buffer, stop) = (source.buffer.clone(), source.stop.clone());
    thread::spawn(move || {
        if let Err(error) = capture_tree(pid, &buffer, &stop) {
            eprintln!("sound of process {pid}: {error}");
            events.send(Event::NoSound).ok();
        }
    });
    source
}

fn capture_tree(pid: u32, buffer: &Mutex<Buffer>, stop: &AtomicBool) -> Result<(), Failure> {
    initialize_mta().ok()?;
    let format = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, 2, None);
    let mut client = AudioClient::new_application_loopback_client(pid, true)?;
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 };
    client.initialize_client(&format, Direction::Capture, mode, None)?;
    let event = client.set_get_eventhandle()?;
    let capture = client.get_audiocaptureclient()?;
    client.start_stream()?;
    let mut bytes = VecDeque::new();
    while !stop.load(Relaxed) {
        event.wait_for_event(200).ok(); // no events come while nothing plays
        while capture.get_next_packet_size()?.unwrap_or(0) > 0 {
            capture.read_from_device_to_deque(&mut bytes)?;
        }
        let samples: Vec<f32> = bytes.make_contiguous().as_chunks().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        bytes.clear();
        buffer.lock().unwrap().push(&samples);
    }
    client.stop_stream()?;
    Ok(())
}

/// Processes with audio open on any sound output.
fn playing_processes() -> Result<Vec<u32>, Failure> {
    let mut pids = Vec::new();
    let devices = DeviceEnumerator::new()?.get_device_collection(Direction::Render)?;
    for index in 0..devices.get_nbr_devices()? {
        // A device that fails, such as one being unplugged, must not silence the others.
        devices.get_device_at_index(index).map_err(Failure::from).and_then(|d| add_playing(&d, &mut pids)).ok();
    }
    Ok(pids)
}

fn add_playing(device: &Device, pids: &mut Vec<u32>) -> Result<(), Failure> {
    let sessions = device.get_iaudiosessionmanager()?.get_audiosessionenumerator()?;
    for index in 0..sessions.get_count()? {
        let session = sessions.get_session(index)?;
        if !matches!(session.get_state()?, SessionState::Expired) {
            pids.push(session.get_process_id()?);
        }
    }
    Ok(())
}

fn processes() -> Result<Vec<Process>> {
    let mut list = Vec::new();
    // SAFETY: the struct size is set as the API requires and the handle is closed at the end.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot, &mut entry);
        while more.is_ok() {
            let end = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            list.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
            more = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot)?;
    }
    Ok(list)
}
