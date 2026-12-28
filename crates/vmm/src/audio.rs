//! Host Windows WASAPI playback session for the sound devices.
//! Only CPU 0 interacts with the channel handle. All COM and WASAPI calls
//! stay on the dedicated MTA worker thread.
use crate::{
    record::{self, Microphone, Recorder},
    sound::{AudioBackend, AudioCmd, AudioDone, SampleFormat, StreamParams},
};
use anyhow::{Context, Result};
use async_channel::{Receiver, Sender, bounded};
use bluevm_core::{AudioMode, Vm};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, PROPERTYKEY, S_FALSE, S_OK},
        Media::{
            Audio::{
                AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, EDataFlow, ERole,
                IAudioClient, IAudioRenderClient, IAudioSessionControl, IMMDeviceEnumerator,
                IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
                WAVE_FORMAT_PCM, WAVEFORMATEX, eConsole, eRender,
            },
            Multimedia::WAVE_FORMAT_IEEE_FLOAT,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
            },
            Threading::{CreateEventW, SetEvent, WaitForMultipleObjects},
        },
    },
    core::{GUID, HSTRING, PCWSTR, Result as WinResult, implement},
};

const CHANNEL_CAPACITY: usize = 512;
const RETRY_INTERVAL: Duration = Duration::from_secs(2);
const WASAPI_WAIT_MS: u32 = 50;
const FALLBACK_WAIT_MS: u32 = 8;

/// Holds the configuration and shared mute states across guest reboots.
pub struct AudioSession {
    enabled: bool,
    vm_name: String,
    muted: Arc<AtomicBool>,
    microphone: Option<Arc<Microphone>>,
}

impl AudioSession {
    /// The guest cannot record without `microphone`.
    pub fn new(vm: &Vm, muted: Arc<AtomicBool>, microphone: Option<Arc<Microphone>>) -> Self {
        Self {
            enabled: vm.audio == AudioMode::On,
            vm_name: vm.name.clone(),
            muted,
            microphone,
        }
    }

    /// The microphone for a new sound device, unless the VM has none.
    pub(crate) fn input(&self) -> Result<Option<Recorder>> {
        let microphone = self.microphone.clone();
        microphone
            .map(|microphone| record::open(self.vm_name.clone(), microphone))
            .transpose()
    }

    /// The host's side of a new sound device, unless the VM has none.
    pub(crate) fn output(&self) -> Result<Option<Box<dyn AudioBackend>>> {
        if !self.enabled {
            return Ok(None);
        }
        let wake = WakeEvent::new()?;
        let (cmd_tx, cmd_rx) = bounded(CHANNEL_CAPACITY);
        let (done_tx, done_rx) = bounded(CHANNEL_CAPACITY);
        let worker_wake = wake.clone();
        let vm_name = self.vm_name.clone();
        let muted = self.muted.clone();
        let worker = thread::Builder::new()
            .name("bluevm-audio".into())
            .spawn(move || {
                worker_loop(vm_name, muted, worker_wake, cmd_rx, done_tx);
            })?;
        Ok(Some(Box::new(WasapiBackend {
            cmd_tx: Some(cmd_tx),
            done_rx,
            wake,
            worker: Some(worker),
        })))
    }
}

pub(crate) struct EventHandle(HANDLE);

// SAFETY: Win32 event handles are thread-safe kernel objects.
unsafe impl Send for EventHandle {}
// SAFETY: Win32 event handles are thread-safe kernel objects.
unsafe impl Sync for EventHandle {}

impl EventHandle {
    pub fn new() -> Result<Self> {
        // SAFETY: creates an unnamed auto-reset event starting nonsignaled.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .context("create audio event")?;
        Ok(Self(handle))
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }

    fn signal(&self) {
        // SAFETY: handle remains valid until Drop closes it.
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        // SAFETY: EventHandle uniquely owns the kernel handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[derive(Clone)]
pub(crate) struct WakeEvent(Arc<EventHandle>);

impl WakeEvent {
    pub fn new() -> Result<Self> {
        Ok(Self(Arc::new(EventHandle::new()?)))
    }

    pub fn handle(&self) -> HANDLE {
        self.0.0
    }

    pub fn signal(&self) {
        self.0.signal();
    }
}

struct WasapiBackend {
    cmd_tx: Option<Sender<AudioCmd>>,
    done_rx: Receiver<AudioDone>,
    wake: WakeEvent,
    worker: Option<JoinHandle<()>>,
}

impl AudioBackend for WasapiBackend {
    fn send(&mut self, cmd: AudioCmd) {
        if let Some(tx) = &self.cmd_tx {
            if let Err(err) = tx.try_send(cmd) {
                tracing::warn!(%err, "audio command queue full");
            }
            self.wake.signal();
        }
    }

    fn try_recv(&mut self) -> Option<AudioDone> {
        self.done_rx.try_recv().ok()
    }
}

impl Drop for WasapiBackend {
    fn drop(&mut self) {
        self.cmd_tx.take();
        self.wake.signal();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("audio worker panicked");
        }
    }
}

pub(crate) struct ComGuard;

impl ComGuard {
    pub fn init() -> Result<Self> {
        // SAFETY: initializes COM MTA for the calling worker thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self)
        } else {
            Err(windows::core::Error::from_hresult(hr)).context("initialize COM MTA")
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: paired with a successful CoInitializeEx on this thread.
        unsafe { CoUninitialize() };
    }
}

#[implement(IMMNotificationClient)]
struct EndpointWatcher {
    flow: EDataFlow,
    dirty: Arc<AtomicBool>,
    wake: WakeEvent,
}

impl IMMNotificationClient_Impl for EndpointWatcher_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> WinResult<()> {
        self.dirty.store(true, Ordering::Release);
        self.wake.signal();
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> WinResult<()> {
        self.dirty.store(true, Ordering::Release);
        self.wake.signal();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> WinResult<()> {
        if flow == self.flow && role == eConsole {
            self.dirty.store(true, Ordering::Release);
            self.wake.signal();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> WinResult<()> {
        Ok(())
    }
}

pub(crate) struct WatcherGuard {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl WatcherGuard {
    pub fn register(
        enumerator: IMMDeviceEnumerator,
        flow: EDataFlow,
        dirty: Arc<AtomicBool>,
        wake: WakeEvent,
    ) -> Result<Self> {
        let client: IMMNotificationClient = EndpointWatcher { flow, dirty, wake }.into();
        // SAFETY: client implements IMMNotificationClient and stays alive until Drop.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }
            .context("register audio endpoint notifications")?;
        Ok(Self { enumerator, client })
    }
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        // SAFETY: paired with RegisterEndpointNotificationCallback above.
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.client);
        }
    }
}

pub(crate) fn wave_format(params: StreamParams) -> WAVEFORMATEX {
    let tag = match params.format {
        SampleFormat::S16 | SampleFormat::S32 => WAVE_FORMAT_PCM as u16,
        SampleFormat::Float => WAVE_FORMAT_IEEE_FLOAT as u16,
    };
    let channels = u16::from(params.channels);
    let bits = params.format.bits();
    let block_align = channels * (bits / 8);
    WAVEFORMATEX {
        wFormatTag: tag,
        nChannels: channels,
        nSamplesPerSec: params.rate_hz,
        nAvgBytesPerSec: params.rate_hz * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}

struct Chunk {
    generation: u64,
    seq: u64,
    data: Vec<u8>,
    offset: usize,
}

impl Chunk {
    fn remaining(&self) -> &[u8] {
        &self.data[self.offset..]
    }
}

struct WasapiStream {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    frame_bytes: usize,
    started: bool,
}

impl WasapiStream {
    fn start(&mut self) -> Result<()> {
        if !self.started {
            // SAFETY: client is initialized with a valid event handle.
            unsafe { self.client.Start() }.context("start WASAPI stream")?;
            self.started = true;
        }
        Ok(())
    }

    fn stop(&mut self) {
        if self.started {
            // SAFETY: client is initialized.
            unsafe {
                let _ = self.client.Stop();
                let _ = self.client.Reset();
            }
            self.started = false;
        }
    }

    fn pump(
        &self,
        active_gen: u64,
        muted: bool,
        fifo: &mut VecDeque<Chunk>,
        done_tx: &Sender<AudioDone>,
    ) -> Result<()> {
        // SAFETY: client and render belong to this initialized shared stream.
        let mut padding = unsafe { self.client.GetCurrentPadding() }?;
        let mut available = self.buffer_frames.saturating_sub(padding);
        while available > 0 {
            while fifo.front().is_some_and(|c| c.generation != active_gen) {
                fifo.pop_front();
            }
            let Some(front) = fifo.front_mut() else {
                break;
            };
            let left_frames = (front.remaining().len() / self.frame_bytes) as u32;
            if left_frames == 0 {
                let done = fifo.pop_front().unwrap();
                let latency_bytes =
                    (u64::from(padding) * self.frame_bytes as u64).min(u32::MAX as u64) as u32;
                let _ = done_tx.try_send(AudioDone {
                    generation: done.generation,
                    seq: done.seq,
                    latency_bytes,
                });
                continue;
            }
            let take = available.min(left_frames);
            let n_bytes = take as usize * self.frame_bytes;
            // SAFETY: GetBuffer returns a writable region of take * frame_bytes bytes.
            let ptr = unsafe { self.render.GetBuffer(take) }?;
            let flags = if muted {
                AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
            } else {
                // SAFETY: dst spans exactly n_bytes valid bytes owned by WASAPI.
                let dst = unsafe { std::slice::from_raw_parts_mut(ptr, n_bytes) };
                dst.copy_from_slice(&front.remaining()[..n_bytes]);
                0
            };
            // SAFETY: paired with GetBuffer(take) above.
            unsafe { self.render.ReleaseBuffer(take, flags) }?;
            front.offset += n_bytes;
            available -= take;
            padding += take;
            if front.remaining().is_empty() {
                let done = fifo.pop_front().unwrap();
                let latency_bytes =
                    (u64::from(padding) * self.frame_bytes as u64).min(u32::MAX as u64) as u32;
                let _ = done_tx.try_send(AudioDone {
                    generation: done.generation,
                    seq: done.seq,
                    latency_bytes,
                });
            }
        }
        // Keep a small silence cushion on brief underruns so WASAPI never stalls.
        let cushion = (self.buffer_frames / 4).max(1);
        if fifo.is_empty() && padding < cushion && available > 0 {
            let fill = available.min(cushion - padding);
            // SAFETY: ReleaseBuffer with AUDCLNT_BUFFERFLAGS_SILENT zeroes fill frames.
            unsafe {
                let _ = self.render.GetBuffer(fill)?;
                self.render
                    .ReleaseBuffer(fill, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            }
        }
        Ok(())
    }
}

impl Drop for WasapiStream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Best-effort label for the volume mixer of Windows.
pub(crate) fn set_session_name(client: &IAudioClient, vm_name: &str) {
    // SAFETY: client is initialized, and the label outlives the call.
    unsafe {
        if let Ok(session) = client.GetService::<IAudioSessionControl>() {
            let label = HSTRING::from(format!("BlueVM — {vm_name}"));
            let _ = session.SetDisplayName(&label, &GUID::zeroed());
        }
    }
}

fn open_wasapi(
    enumerator: &IMMDeviceEnumerator,
    render_event: &EventHandle,
    params: StreamParams,
    vm_name: &str,
) -> Result<WasapiStream> {
    // SAFETY: enumerator is valid on this COM MTA thread.
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .context("get default audio output device")?;
    // SAFETY: activates IAudioClient on the selected audio endpoint.
    let client: IAudioClient =
        unsafe { device.Activate(CLSCTX_ALL, None) }.context("activate audio client")?;
    let mut default_period = 0i64;
    // SAFETY: writes one i64 default device period in 100 ns units.
    unsafe { client.GetDevicePeriod(Some(&mut default_period), None) }
        .context("query audio device period")?;
    let buf_hns = default_period.saturating_mul(4).clamp(300_000, 600_000);
    let wfx = wave_format(params);
    // SAFETY: initializes shared event-driven playback with PCM conversion enabled.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            buf_hns,
            0,
            &wfx,
            None,
        )
    }
    .context("initialize WASAPI playback")?;
    // SAFETY: render_event outlives the WasapiStream returned here.
    unsafe { client.SetEventHandle(render_event.0) }.context("bind audio event handle")?;
    // SAFETY: client is initialized.
    let buffer_frames = unsafe { client.GetBufferSize() }.context("query audio buffer size")?;
    // SAFETY: client is initialized for rendering.
    let render: IAudioRenderClient =
        unsafe { client.GetService() }.context("acquire audio render client")?;
    set_session_name(&client, vm_name);
    Ok(WasapiStream {
        client,
        render,
        buffer_frames,
        frame_bytes: params.frame_bytes(),
        started: false,
    })
}

struct FallbackClock {
    rate_hz: u32,
    frame_bytes: usize,
    cap_frames: u64,
    buffered_frames: u64,
    last_tick: Instant,
    last_retry: Instant,
}

impl FallbackClock {
    fn new(params: StreamParams, now: Instant) -> Self {
        let cap_frames = (u64::from(params.rate_hz) * 40 / 1000).max(1);
        Self {
            rate_hz: params.rate_hz,
            frame_bytes: params.frame_bytes(),
            cap_frames,
            buffered_frames: 0,
            last_tick: now,
            last_retry: now,
        }
    }

    fn reset(&mut self, now: Instant) {
        self.buffered_frames = 0;
        self.last_tick = now;
    }

    fn pump(
        &mut self,
        now: Instant,
        active_gen: u64,
        fifo: &mut VecDeque<Chunk>,
        done_tx: &Sender<AudioDone>,
    ) {
        let elapsed = now.saturating_duration_since(self.last_tick);
        let drained = (elapsed.as_nanos() * u128::from(self.rate_hz) / 1_000_000_000) as u64;
        if drained > 0 {
            self.buffered_frames = self.buffered_frames.saturating_sub(drained);
            self.last_tick = now;
        }
        let mut avail = self.cap_frames.saturating_sub(self.buffered_frames) as usize;
        while avail > 0 {
            while fifo.front().is_some_and(|c| c.generation != active_gen) {
                fifo.pop_front();
            }
            let Some(front) = fifo.front_mut() else {
                break;
            };
            let left_frames = front.remaining().len() / self.frame_bytes;
            if left_frames == 0 {
                let done = fifo.pop_front().unwrap();
                let latency_bytes =
                    (self.buffered_frames * self.frame_bytes as u64).min(u32::MAX as u64) as u32;
                let _ = done_tx.try_send(AudioDone {
                    generation: done.generation,
                    seq: done.seq,
                    latency_bytes,
                });
                continue;
            }
            let take = avail.min(left_frames);
            front.offset += take * self.frame_bytes;
            avail -= take;
            self.buffered_frames += take as u64;
            if front.remaining().is_empty() {
                let done = fifo.pop_front().unwrap();
                let latency_bytes =
                    (self.buffered_frames * self.frame_bytes as u64).min(u32::MAX as u64) as u32;
                let _ = done_tx.try_send(AudioDone {
                    generation: done.generation,
                    seq: done.seq,
                    latency_bytes,
                });
            }
        }
    }
}

enum OutputState {
    Closed,
    Wasapi(WasapiStream),
    Fallback(FallbackClock),
}

struct Worker {
    vm_name: String,
    muted: Arc<AtomicBool>,
    done_tx: Sender<AudioDone>,
    enumerator: Option<IMMDeviceEnumerator>,
    render_event: EventHandle,
    dirty: Arc<AtomicBool>,
    active_gen: u64,
    params: Option<StreamParams>,
    running: bool,
    fifo: VecDeque<Chunk>,
    output: OutputState,
}

impl Worker {
    fn open_output(&mut self, params: StreamParams) {
        self.output = OutputState::Closed;
        if let Some(enumerator) = &self.enumerator {
            match open_wasapi(enumerator, &self.render_event, params, &self.vm_name) {
                Ok(stream) => {
                    tracing::info!(
                        rate = params.rate_hz,
                        channels = params.channels,
                        format = ?params.format,
                        "WASAPI audio stream ready"
                    );
                    self.output = OutputState::Wasapi(stream);
                    return;
                }
                Err(error) => {
                    tracing::debug!(%error, "WASAPI unavailable, using silent timing fallback");
                }
            }
        }
        self.output = OutputState::Fallback(FallbackClock::new(params, Instant::now()));
    }

    fn handle_cmd(&mut self, cmd: AudioCmd) {
        match cmd {
            AudioCmd::Prepare { generation, params } => {
                self.active_gen = generation;
                self.params = Some(params);
                self.running = false;
                self.fifo.clear();
                self.dirty.store(false, Ordering::Release);
                self.open_output(params);
            }
            AudioCmd::Start { generation } => {
                if generation != self.active_gen {
                    return;
                }
                self.running = true;
                if matches!(self.output, OutputState::Closed)
                    && let Some(params) = self.params
                {
                    self.open_output(params);
                }
                let failed = match &mut self.output {
                    OutputState::Wasapi(stream) => stream.start().err(),
                    OutputState::Fallback(clock) => {
                        clock.reset(Instant::now());
                        None
                    }
                    OutputState::Closed => None,
                };
                if let Some(error) = failed {
                    tracing::debug!(%error, "failed to start WASAPI, falling back");
                    if let Some(params) = self.params {
                        self.output =
                            OutputState::Fallback(FallbackClock::new(params, Instant::now()));
                    }
                }
                self.pump();
            }
            AudioCmd::Stop { generation } => {
                if generation != self.active_gen {
                    return;
                }
                self.running = false;
                if let OutputState::Wasapi(stream) = &mut self.output {
                    stream.stop();
                }
            }
            AudioCmd::Release { generation } => {
                self.active_gen = generation;
                self.running = false;
                self.fifo.clear();
                self.output = OutputState::Closed;
            }
            AudioCmd::Write {
                generation,
                seq,
                pcm,
            } => {
                if generation == self.active_gen {
                    self.fifo.push_back(Chunk {
                        generation,
                        seq,
                        data: pcm,
                        offset: 0,
                    });
                }
            }
        }
    }

    fn reopen_if_needed(&mut self) {
        let Some(params) = self.params else {
            return;
        };
        let dirty = self.dirty.swap(false, Ordering::AcqRel);
        let should_retry_fallback = matches!(
            &self.output,
            OutputState::Fallback(clock) if clock.last_retry.elapsed() >= RETRY_INTERVAL
        );
        if dirty || should_retry_fallback {
            self.open_output(params);
            if self.running
                && let OutputState::Wasapi(stream) = &mut self.output
                && let Err(error) = stream.start()
            {
                tracing::debug!(%error, "failed to restart WASAPI after switch");
                self.output = OutputState::Fallback(FallbackClock::new(params, Instant::now()));
            }
        }
    }

    fn pump(&mut self) {
        if !self.running {
            return;
        }
        self.reopen_if_needed();
        let failed = match &mut self.output {
            OutputState::Wasapi(stream) => stream
                .pump(
                    self.active_gen,
                    self.muted.load(Ordering::Relaxed),
                    &mut self.fifo,
                    &self.done_tx,
                )
                .err(),
            OutputState::Fallback(clock) => {
                clock.pump(
                    Instant::now(),
                    self.active_gen,
                    &mut self.fifo,
                    &self.done_tx,
                );
                None
            }
            OutputState::Closed => None,
        };
        if let Some(error) = failed {
            tracing::debug!(%error, "WASAPI stream lost, attempting recovery");
            if let Some(params) = self.params {
                self.dirty.store(false, Ordering::Release);
                self.open_output(params);
                if let OutputState::Wasapi(stream) = &mut self.output
                    && stream.start().is_ok()
                {
                    let _ = stream.pump(
                        self.active_gen,
                        self.muted.load(Ordering::Relaxed),
                        &mut self.fifo,
                        &self.done_tx,
                    );
                } else {
                    self.output = OutputState::Fallback(FallbackClock::new(params, Instant::now()));
                }
            } else {
                self.output = OutputState::Closed;
            }
        }
    }

    fn wait_timeout_ms(&self) -> u32 {
        if !self.running {
            u32::MAX
        } else if matches!(self.output, OutputState::Wasapi(_)) {
            WASAPI_WAIT_MS
        } else {
            FALLBACK_WAIT_MS
        }
    }
}

fn worker_loop(
    vm_name: String,
    muted: Arc<AtomicBool>,
    wake: WakeEvent,
    cmd_rx: Receiver<AudioCmd>,
    done_tx: Sender<AudioDone>,
) {
    let _com = match ComGuard::init() {
        Ok(guard) => guard,
        Err(error) => {
            tracing::warn!(%error, "COM initialization failed; running audio silently");
            return silent_only_loop(wake, cmd_rx, done_tx);
        }
    };
    let render_event = match EventHandle::new() {
        Ok(event) => event,
        Err(error) => {
            tracing::warn!(%error, "failed to create audio render event; running silently");
            return silent_only_loop(wake, cmd_rx, done_tx);
        }
    };
    let dirty = Arc::new(AtomicBool::new(false));
    // SAFETY: creates the system MMDeviceEnumerator on this COM MTA thread.
    let enumerator: Option<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok();
    let _watcher = enumerator.as_ref().and_then(|e| {
        WatcherGuard::register(e.clone(), eRender, dirty.clone(), wake.clone())
            .inspect_err(|error| tracing::debug!(%error, "endpoint watcher unavailable"))
            .ok()
    });
    let mut worker = Worker {
        vm_name,
        muted,
        done_tx,
        enumerator,
        render_event,
        dirty,
        active_gen: 0,
        params: None,
        running: false,
        fifo: VecDeque::new(),
        output: OutputState::Closed,
    };
    let handles = [wake.handle(), worker.render_event.0];
    loop {
        let mut closed = false;
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => worker.handle_cmd(cmd),
                Err(async_channel::TryRecvError::Empty) => break,
                Err(async_channel::TryRecvError::Closed) => {
                    closed = true;
                    break;
                }
            }
        }
        if closed {
            break;
        }
        worker.pump();
        let timeout_ms = worker.wait_timeout_ms();
        // SAFETY: both event handles remain valid for the duration of this loop.
        unsafe {
            let _ = WaitForMultipleObjects(&handles, false, timeout_ms);
        }
    }
}

fn silent_only_loop(wake: WakeEvent, cmd_rx: Receiver<AudioCmd>, done_tx: Sender<AudioDone>) {
    let mut active_gen = 0u64;
    let mut running = false;
    let mut fifo = VecDeque::new();
    let mut clock: Option<FallbackClock> = None;
    loop {
        let mut closed = false;
        loop {
            match cmd_rx.try_recv() {
                Ok(AudioCmd::Prepare { generation, params }) => {
                    active_gen = generation;
                    running = false;
                    fifo.clear();
                    clock = Some(FallbackClock::new(params, Instant::now()));
                }
                Ok(AudioCmd::Start { generation }) if generation == active_gen => {
                    running = true;
                    if let Some(c) = &mut clock {
                        c.reset(Instant::now());
                    }
                }
                Ok(AudioCmd::Stop { generation }) if generation == active_gen => {
                    running = false;
                }
                Ok(AudioCmd::Release { generation }) => {
                    active_gen = generation;
                    running = false;
                    fifo.clear();
                    clock = None;
                }
                Ok(AudioCmd::Write {
                    generation,
                    seq,
                    pcm,
                }) if generation == active_gen => {
                    fifo.push_back(Chunk {
                        generation,
                        seq,
                        data: pcm,
                        offset: 0,
                    });
                }
                Ok(_) => (),
                Err(async_channel::TryRecvError::Empty) => break,
                Err(async_channel::TryRecvError::Closed) => {
                    closed = true;
                    break;
                }
            }
        }
        if closed {
            break;
        }
        if running && let Some(c) = &mut clock {
            c.pump(Instant::now(), active_gen, &mut fifo, &done_tx);
        }
        let timeout_ms = if running { FALLBACK_WAIT_MS } else { u32::MAX };
        let handles = [wake.handle()];
        // SAFETY: wake handle remains valid for the duration of this loop.
        unsafe {
            let _ = WaitForMultipleObjects(&handles, false, timeout_ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveformat_matches_all_supported_params() {
        for format in [SampleFormat::S16, SampleFormat::S32, SampleFormat::Float] {
            for channels in [1u8, 2u8] {
                for rate_hz in [8_000, 44_100, 48_000, 192_000] {
                    let params = StreamParams {
                        format,
                        rate_hz,
                        channels,
                        buffer_bytes: 16384,
                        period_bytes: 4096,
                    };
                    let wf = wave_format(params);
                    let expected_tag = match format {
                        SampleFormat::Float => WAVE_FORMAT_IEEE_FLOAT as u16,
                        SampleFormat::S16 | SampleFormat::S32 => WAVE_FORMAT_PCM as u16,
                    };
                    let expected_align = u16::from(channels) * (format.bits() / 8);
                    let tag = wf.wFormatTag;
                    let ch = wf.nChannels;
                    let rate = wf.nSamplesPerSec;
                    let bits = wf.wBitsPerSample;
                    let align = wf.nBlockAlign;
                    let avg = wf.nAvgBytesPerSec;
                    let cb = wf.cbSize;
                    assert_eq!(tag, expected_tag);
                    assert_eq!(ch, u16::from(channels));
                    assert_eq!(rate, rate_hz);
                    assert_eq!(bits, format.bits());
                    assert_eq!(align, expected_align);
                    assert_eq!(avg, rate_hz * u32::from(expected_align));
                    assert_eq!(cb, 0);
                }
            }
        }
    }

    #[test]
    fn fallback_clock_paces_and_honors_release() {
        let params = StreamParams {
            format: SampleFormat::S16,
            rate_hz: 1_000,
            channels: 1,
            buffer_bytes: 160,
            period_bytes: 40,
        };
        let t0 = Instant::now();
        let mut clock = FallbackClock::new(params, t0);
        let (done_tx, done_rx) = bounded(16);
        let mut fifo = VecDeque::new();
        // 40 frames (cap) + 20 frames (exceeds cap)
        fifo.push_back(Chunk {
            generation: 1,
            seq: 10,
            data: vec![0; 80],
            offset: 0,
        });
        fifo.push_back(Chunk {
            generation: 1,
            seq: 11,
            data: vec![0; 40],
            offset: 0,
        });
        // Stale chunk from previous generation should be skipped.
        fifo.push_back(Chunk {
            generation: 0,
            seq: 99,
            data: vec![0; 20],
            offset: 0,
        });
        clock.pump(t0, 1, &mut fifo, &done_tx);
        let first = done_rx.try_recv().unwrap();
        assert_eq!(first.generation, 1);
        assert_eq!(first.seq, 10);
        assert_eq!(first.latency_bytes, 80);
        assert!(done_rx.try_recv().is_err());

        // Advancing 20 ms drains 20 frames and completes chunk 11.
        clock.pump(t0 + Duration::from_millis(20), 1, &mut fifo, &done_tx);
        let second = done_rx.try_recv().unwrap();
        assert_eq!(second.generation, 1);
        assert_eq!(second.seq, 11);
        assert!(second.latency_bytes <= 80);
        // Stale chunk never emits a completion.
        clock.pump(t0 + Duration::from_millis(100), 1, &mut fifo, &done_tx);
        assert!(done_rx.try_recv().is_err());
    }
}
