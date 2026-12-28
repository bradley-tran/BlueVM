//! Records from the microphone of the host for the sound devices. Windows only
//! sees a recording while a program in the guest records.
//!
//! The devices read at the pace of the host's clock, corrected by up to 2%,
//! because the microphone has a clock of its own. If it delivers nothing, the
//! guest gets silence: Linux gives up on a device without progress.
use crate::{
    audio::{ComGuard, EventHandle, WakeEvent, WatcherGuard, set_session_name, wave_format},
    lock,
    sound::StreamParams,
};
use anyhow::{Context, Result};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread::{self, JoinHandle},
};
use windows::Win32::{
    Foundation::{E_ACCESSDENIED, ERROR_NOT_FOUND},
    Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
        eCapture, eConsole,
    },
    System::{
        Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree},
        Threading::WaitForMultipleObjects,
    },
};

/// What waits between the microphone and the guest, in seconds. Windows
/// delivers 10 ms at once.
const TARGET: f64 = 0.03;
/// Older sound is dropped.
const MOST: f64 = 0.2;
const MAX_CORRECTION: f64 = 0.02;
/// The time over which the amount of waiting sound is averaged.
const AVERAGE: f64 = 0.25;

const POLL_MS: u32 = 50;
const RETRY_MS: u32 = 2000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MicrophoneState {
    /// No program in the guest records.
    #[default]
    Idle,
    Recording,
    Missing,
    /// By the privacy settings of Windows.
    Blocked,
    Failed,
}

/// What the console and the devices share, also across restarts of the guest.
#[derive(Default)]
pub struct Microphone {
    pub muted: AtomicBool,
    state: AtomicU8,
}

impl Microphone {
    pub fn state(&self) -> MicrophoneState {
        use MicrophoneState::*;
        let states = [Idle, Recording, Missing, Blocked, Failed];
        states[usize::from(self.state.load(Ordering::Acquire))]
    }

    fn set(&self, state: MicrophoneState) {
        let before = self.state.swap(state as u8, Ordering::AcqRel);
        if before != state as u8 {
            tracing::info!(?state, "microphone");
        }
    }
}

/// The host's side. Sound is in the format of the last `set`.
pub(crate) trait RecordBackend: Send {
    /// Start in this format, or stop.
    fn set(&mut self, params: Option<StreamParams>);
    /// The bytes that are waiting.
    fn waiting(&self) -> usize;
    fn read(&mut self, data: &mut [u8]);
    fn skip(&mut self, bytes: usize);
}

/// Gives a device what the host records.
pub(crate) struct Recorder {
    backend: Box<dyn RecordBackend>,
    microphone: Arc<Microphone>,
    params: Option<StreamParams>,
    /// Enough was waiting, so reading has begun.
    flowing: bool,
    /// Average time in seconds of what is waiting.
    level: f64,
}

impl Recorder {
    pub fn new(backend: Box<dyn RecordBackend>, microphone: Arc<Microphone>) -> Self {
        Self {
            backend,
            microphone,
            params: None,
            flowing: false,
            level: TARGET,
        }
    }

    pub fn set(&mut self, params: Option<StreamParams>) {
        if self.params == params {
            return;
        }
        self.params = params;
        self.backend.set(params);
        self.flowing = false;
        self.level = TARGET;
    }

    /// How fast the device has to read for a constant delay.
    pub fn speed(&self) -> f64 {
        let off = (self.level - TARGET) / TARGET;
        1. + (MAX_CORRECTION * off).clamp(-MAX_CORRECTION, MAX_CORRECTION)
    }

    /// Fill this with whole frames of sound, or with silence.
    pub fn read(&mut self, data: &mut [u8]) {
        let Some(params) = self.params else {
            data.fill(0);
            return;
        };
        let frame = params.frame_bytes();
        let rate = f64::from(params.rate_hz) * frame as f64;
        let bytes = |seconds: f64| (seconds * rate) as usize / frame * frame;
        let mut waiting = self.backend.waiting();
        if waiting > bytes(MOST) {
            let old = waiting - bytes(TARGET);
            self.backend.skip(old);
            waiting -= old;
            self.level = TARGET;
        }
        if !self.flowing && waiting >= bytes(TARGET) {
            self.flowing = true;
            self.level = TARGET;
        }
        if self.flowing {
            let part = (data.len() as f64 / rate / AVERAGE).min(1.);
            self.level += (waiting as f64 / rate - self.level) * part;
        }
        let sound = match self.flowing {
            true => waiting.min(data.len()),
            false => 0,
        };
        self.backend.read(&mut data[..sound]);
        data[sound..].fill(0);
        // One pause is better than many.
        self.flowing &= sound == data.len();
        if self.microphone.muted.load(Ordering::Relaxed) {
            data.fill(0);
        }
    }
}

/// What the thread should do, and what it has recorded.
#[derive(Default)]
struct Buffer {
    /// Goes up with every change of `params`.
    generation: u64,
    params: Option<StreamParams>,
    closed: bool,
    data: VecDeque<u8>,
}

struct Wasapi {
    buffer: Arc<Mutex<Buffer>>,
    wake: WakeEvent,
    worker: Option<JoinHandle<()>>,
}

impl RecordBackend for Wasapi {
    fn set(&mut self, params: Option<StreamParams>) {
        let mut buffer = lock(&self.buffer);
        buffer.generation += 1;
        buffer.params = params;
        buffer.data.clear();
        drop(buffer);
        self.wake.signal();
    }

    fn waiting(&self) -> usize {
        lock(&self.buffer).data.len()
    }

    fn read(&mut self, data: &mut [u8]) {
        let mut buffer = lock(&self.buffer);
        let len = data.len();
        for (to, from) in data.iter_mut().zip(buffer.data.drain(..len)) {
            *to = from;
        }
    }

    fn skip(&mut self, bytes: usize) {
        lock(&self.buffer).data.drain(..bytes);
    }
}

impl Drop for Wasapi {
    fn drop(&mut self) {
        lock(&self.buffer).closed = true;
        self.wake.signal();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("microphone thread panicked");
        }
    }
}

/// A recorder for the default microphone of the host.
pub(crate) fn open(vm_name: String, microphone: Arc<Microphone>) -> Result<Recorder> {
    let buffer = Arc::new(Mutex::new(Buffer::default()));
    let wake = WakeEvent::new()?;
    let (shared, woken, mic) = (buffer.clone(), wake.clone(), microphone.clone());
    let worker = thread::Builder::new()
        .name("bluevm-microphone".into())
        .spawn(move || {
            if let Err(error) = work(&vm_name, &mic, &shared, woken) {
                tracing::warn!("no microphone: {error:#}");
                mic.set(MicrophoneState::Failed);
            }
        })?;
    let backend = Wasapi {
        buffer,
        wake,
        worker: Some(worker),
    };
    Ok(Recorder::new(Box::new(backend), microphone))
}

/// An open microphone.
struct Capture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    frame_bytes: usize,
    device: String,
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: client is initialized.
        let _ = unsafe { self.client.Stop() };
    }
}

fn default_device(enumerator: &IMMDeviceEnumerator) -> Result<(IMMDevice, String)> {
    // SAFETY: enumerator is valid on this COM MTA thread, and the identifier
    // that Windows allocated is freed after it was copied.
    unsafe {
        let device = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .context("find a microphone")?;
        let id = device.GetId().context("identify the microphone")?;
        let name = String::from_utf16_lossy(id.as_wide());
        CoTaskMemFree(Some(id.0.cast()));
        Ok((device, name))
    }
}

impl Capture {
    fn open(
        enumerator: &IMMDeviceEnumerator,
        event: &EventHandle,
        params: StreamParams,
        vm_name: &str,
    ) -> Result<Self> {
        let (endpoint, device) = default_device(enumerator)?;
        let format = wave_format(params);
        // SAFETY: the interfaces stay on this COM MTA thread, and the event
        // outlives the client.
        unsafe {
            let client: IAudioClient = endpoint
                .Activate(CLSCTX_ALL, None)
                .context("activate the microphone")?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    1_000_000, // 100 ms
                    0,
                    &format,
                    None,
                )
                .context("open the microphone")?;
            client.SetEventHandle(event.raw())?;
            let capture = client.GetService()?;
            set_session_name(&client, vm_name);
            client.Start().context("start the microphone")?;
            Ok(Self {
                client,
                capture,
                frame_bytes: params.frame_bytes(),
                device,
            })
        }
    }

    /// Take everything that Windows has.
    fn take(&self, data: &mut Vec<u8>) -> Result<()> {
        // SAFETY: a packet is valid until its release, and each GetBuffer is
        // paired with a ReleaseBuffer.
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut packet, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                self.capture
                    .GetBuffer(&mut packet, &mut frames, &mut flags, None, None)?;
                let bytes = frames as usize * self.frame_bytes;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || packet.is_null() {
                    data.resize(data.len() + bytes, 0);
                } else {
                    data.extend_from_slice(std::slice::from_raw_parts(packet, bytes));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

/// Why the microphone cannot be opened.
fn reason(error: &anyhow::Error) -> MicrophoneState {
    match error
        .downcast_ref::<windows::core::Error>()
        .map(|e| e.code())
    {
        Some(E_ACCESSDENIED) => MicrophoneState::Blocked,
        Some(code) if code == ERROR_NOT_FOUND.to_hresult() => MicrophoneState::Missing,
        _ => MicrophoneState::Failed,
    }
}

fn work(
    vm_name: &str,
    microphone: &Microphone,
    buffer: &Mutex<Buffer>,
    wake: WakeEvent,
) -> Result<()> {
    let _com = ComGuard::init()?;
    let event = EventHandle::new()?;
    let changed = Arc::new(AtomicBool::new(false));
    // SAFETY: creates the system MMDeviceEnumerator on this COM MTA thread.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?;
    let _watcher =
        WatcherGuard::register(enumerator.clone(), eCapture, changed.clone(), wake.clone())
            .inspect_err(|error| tracing::debug!(%error, "endpoint watcher unavailable"))
            .ok();
    let handles = [wake.handle(), event.raw()];
    let mut capture: Option<Capture> = None;
    let mut present = 0;
    loop {
        let (generation, params) = {
            let buffer = lock(buffer);
            if buffer.closed {
                microphone.set(MicrophoneState::Idle);
                return Ok(());
            }
            (buffer.generation, buffer.params)
        };
        if generation != present {
            present = generation;
            capture = None;
        }
        // The user has chosen another one.
        if changed.swap(false, Ordering::AcqRel)
            && let Some(open) = &capture
            && default_device(&enumerator).is_ok_and(|(_, device)| device != open.device)
        {
            capture = None;
        }
        let mut data = Vec::new();
        if let Some(open) = &capture
            && let Err(error) = open.take(&mut data)
        {
            tracing::debug!(%error, "lost the microphone");
            capture = None;
        }
        if let Some(params) = params
            && capture.is_none()
        {
            match Capture::open(&enumerator, &event, params, vm_name) {
                Ok(open) => {
                    capture = Some(open);
                    microphone.set(MicrophoneState::Recording);
                }
                Err(error) => {
                    let state = reason(&error);
                    if state == MicrophoneState::Failed && microphone.state() != state {
                        tracing::warn!("cannot open the microphone: {error:#}");
                    }
                    microphone.set(state);
                }
            }
        }
        if params.is_none() {
            microphone.set(MicrophoneState::Idle);
        }
        if !data.is_empty() {
            let mut buffer = lock(buffer);
            if buffer.generation == generation {
                buffer.data.extend(data);
                // Nobody reads while the VM stands still.
                let most = params.map_or(0, |p| p.rate_hz as usize * p.frame_bytes());
                let old = buffer.data.len().saturating_sub(most);
                buffer.data.drain(..old);
            }
        }
        let timeout = match (params, &capture) {
            (None, _) => u32::MAX,
            (_, Some(_)) => POLL_MS,
            (_, None) => RETRY_MS,
        };
        // SAFETY: both handles stay valid during this loop.
        unsafe { WaitForMultipleObjects(&handles, false, timeout) };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sound::SampleFormat;
    use std::time::Duration;

    /// A microphone that a test fills.
    #[derive(Clone, Default)]
    pub(crate) struct Source(Arc<Mutex<Spoken>>);

    #[derive(Default)]
    struct Spoken {
        asked: Vec<Option<StreamParams>>,
        sound: VecDeque<u8>,
    }

    impl RecordBackend for Source {
        fn set(&mut self, params: Option<StreamParams>) {
            let mut source = lock(&self.0);
            source.asked.push(params);
            source.sound.clear();
        }
        fn waiting(&self) -> usize {
            lock(&self.0).sound.len()
        }
        fn read(&mut self, data: &mut [u8]) {
            let part = lock(&self.0).sound.drain(..data.len()).collect::<Vec<_>>();
            data.copy_from_slice(&part);
        }
        fn skip(&mut self, bytes: usize) {
            lock(&self.0).sound.drain(..bytes);
        }
    }

    impl Source {
        pub fn recorder(&self) -> Recorder {
            Recorder::new(Box::new(self.clone()), Default::default())
        }
        pub fn speak(&self, data: &[u8]) {
            lock(&self.0).sound.extend(data);
        }
        /// The formats that the device has asked for since the last time.
        pub fn asked(&self) -> Vec<Option<StreamParams>> {
            std::mem::take(&mut lock(&self.0).asked)
        }
    }

    const PARAMS: StreamParams = StreamParams {
        format: SampleFormat::S16,
        rate_hz: 48_000,
        channels: 1,
        buffer_bytes: 9600,
        period_bytes: 960,
    };

    #[test]
    fn silence_until_enough_is_waiting() {
        let source = Source::default();
        let mut recorder = source.recorder();
        let mut data = [1; 96];
        // Not without a format.
        source.speak(&[5; 9600]);
        recorder.read(&mut data);
        assert_eq!(data, [0; 96]);
        recorder.set(Some(PARAMS));
        recorder.set(Some(PARAMS));
        assert_eq!(source.asked(), [Some(PARAMS)]);
        source.speak(&[5; 2878]);
        recorder.read(&mut data);
        assert_eq!(data, [0; 96]);
        source.speak(&[5; 2]);
        for _ in 0..30 {
            recorder.read(&mut data);
            assert_eq!(data, [5; 96]);
        }
        // It is empty, and starts again with enough.
        source.speak(&[6; 48]);
        recorder.read(&mut data);
        assert_eq!(
            (data[..48].to_vec(), data[48..].to_vec()),
            (vec![6; 48], vec![0; 48])
        );
        source.speak(&[7; 1000]);
        recorder.read(&mut data);
        assert_eq!(data, [0; 96]);
        source.speak(&[7; 2000]);
        recorder.read(&mut data);
        assert_eq!(data, [7; 96]);

        // The sound goes on behind the silence.
        recorder.microphone.muted.store(true, Ordering::Relaxed);
        let before = lock(&source.0).sound.len();
        recorder.read(&mut data);
        assert_eq!((data, lock(&source.0).sound.len()), ([0; 96], before - 96));
        recorder.microphone.muted.store(false, Ordering::Relaxed);

        // Nothing old after a pause.
        source.speak(&[8; 20_000]);
        source.speak(&[9; 2880]);
        recorder.read(&mut data);
        assert_eq!(data, [9; 96]);
        recorder.set(None);
        assert_eq!(source.asked(), [None]);
    }

    /// The microphone runs 0.1% slower or faster than the clock of the PC, and
    /// delivers 10 ms at once.
    #[test]
    fn the_delay_stays_constant() {
        for drift in [0.999, 1., 1.001] {
            let source = Source::default();
            let mut recorder = source.recorder();
            recorder.set(Some(PARAMS));
            let (mut due, mut made, mut sent) = (0f64, 0f64, 0usize);
            let mut gaps = 0;
            for ms in 1..=60_000 {
                made += 48. * drift;
                if ms % 10 == 0 {
                    let frames = made as usize - sent;
                    sent += frames;
                    source.speak(&vec![1; 2 * frames]);
                }
                due += 48. * recorder.speed();
                let mut data = vec![0; due as usize * 2];
                due = due.fract();
                recorder.read(&mut data);
                if ms > 1000 {
                    gaps += data.iter().filter(|&&b| b == 0).count();
                    let waiting = lock(&source.0).sound.len();
                    assert!((480..5760).contains(&waiting), "{drift} {ms} {waiting}");
                }
            }
            assert_eq!(gaps, 0, "{drift}");
        }
    }

    #[test]
    fn reasons_for_the_console() {
        let error = |code| anyhow::Error::from(windows::core::Error::from_hresult(code));
        let microphone = Microphone::default();
        for (error, state) in [
            (error(E_ACCESSDENIED), MicrophoneState::Blocked),
            (
                error(ERROR_NOT_FOUND.to_hresult()),
                MicrophoneState::Missing,
            ),
            (anyhow::anyhow!("other"), MicrophoneState::Failed),
        ] {
            microphone.set(reason(&error.context("open the microphone")));
            assert_eq!(microphone.state(), state);
        }
        microphone.set(MicrophoneState::Idle);
        assert_eq!(microphone.state(), MicrophoneState::Idle);
    }

    /// The thread runs, but nobody records, so Windows shows no recording.
    #[test]
    fn an_unused_microphone_stays_closed() {
        let microphone = Arc::new(Microphone::default());
        let mut recorder = open("Test".into(), microphone.clone()).unwrap();
        thread::sleep(Duration::from_millis(50));
        assert_eq!(microphone.state(), MicrophoneState::Idle);
        let mut data = [1; 8];
        recorder.read(&mut data);
        assert_eq!(data, [0; 8]);
        drop(recorder);
        assert_eq!(Arc::strong_count(&microphone), 1);
    }
}
