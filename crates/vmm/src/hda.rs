//! Intel's HD Audio controller with one playback stream, and a codec with a
//! pair of speakers. Windows has a driver for it, but none for virtio sound.
//!
//! The stream reads the guest's memory at the pace of the host's clock, so the
//! guest always sees where the playback is. That pace follows the output device
//! of the host by up to 2%, because no two clocks run at the same speed.
use crate::{
    function::Function,
    ioapic::InterruptSink,
    machine::Ram,
    sound::{AudioBackend, AudioCmd, SLOT, SampleFormat, StreamParams},
    state::saved,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const WINDOW: u32 = 0x4000;
const WALL_CLOCK: u64 = 24_000_000;

/// 64-bit addresses, one output stream.
const CAPABILITIES: u32 = 1 << 12 | 1;
/// Both rings have 256 entries and no other size.
const RING_SIZE: u32 = 0x42;

const CONTROL_RUNNING: u32 = 1;
const CONTROL_FLUSH: u32 = 2;
const CONTROL_WRITABLE: u32 = CONTROL_RUNNING | 1 << 8;

// Bits of the interrupt registers.
const ANY: u32 = 1 << 31;
const CONTROLLER: u32 = 1 << 30;
const STREAM: u32 = 1;

// Bits of a stream's control and status.
const RESET: u32 = 1;
const RUN: u32 = 1 << 1;
/// Interrupts for a complete buffer, a missed deadline and a bad list.
const ENABLES: u32 = 0b11100;
const STREAM_WRITABLE: u32 = RESET | RUN | ENABLES | 0xff << 16;
const COMPLETE: u32 = 1 << 2;
const BAD_LIST: u32 = 1 << 4;
const READY: u32 = 1 << 5;

/// The most that the stream catches up after the host did not run it.
const MAX_STEP: Duration = Duration::from_millis(20);
/// How much the host has to play, including its own buffer.
const TARGET_DELAY: f64 = 0.025;
const MAX_CORRECTION: f64 = 0.02;
/// The host's output does not move at all if it has this much.
const MAX_DELAY: f64 = 0.5;
/// The length of the parts that the host gets.
const PART: f64 = 0.003;

/// What the guest knows about the stream.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Stream {
    control: u32,
    status: u32,
    /// Bytes from the start of the guest's ring to the playback.
    position: u32,
    length: u32,
    last_buffer: u8,
    format: u16,
    list: u64,
    buffer: u8,
    /// Position in this buffer.
    offset: u32,
}

/// The device behind the controller that makes sounds. It has a converter for
/// the stream and the speakers.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Codec {
    /// Power states of the function, the converter and the speakers.
    power: [u8; 3],
    format: u16,
    /// Number of the stream and its first channel.
    stream: u8,
    output: u8,
    amplifier: u8,
    unsolicited: u8,
}

impl Codec {
    const ID: u32 = 0x1af4_0010;
    /// Power on, and speakers that are built in and have no jack.
    const SPEAKERS: u32 = 0x9017_0110;
    /// 44.1, 48 and 96 kHz with 16 and 24 bits.
    const FORMATS: u32 = 1 << 19 | 1 << 17 | 1 << 8 | 1 << 6 | 1 << 5;

    fn parameter(&self, node: u32, parameter: u32) -> u32 {
        match (node, parameter) {
            (0, 0x00) => Self::ID,
            (0, 0x02) => 0x0010_0100, // version 1.0
            (0, 0x04) => 1 << 16 | 1, // one function
            (1, 0x04) => 2 << 16 | 2, // two nodes
            (1, 0x05) => 1,           // sound
            (1 | 2, 0x0a) => Self::FORMATS,
            (1 | 2, 0x0b) => 1, // PCM
            // A converter with its own formats, and a pin with one source. Both
            // are stereo and have power states.
            (2, 0x09) => 1 << 10 | 1 << 4 | 1,
            (3, 0x09) => 4 << 20 | 1 << 10 | 1 << 8 | 1,
            (3, 0x0c) => 1 << 16 | 1 << 4, // output with an amplifier
            (3, 0x0e) => 1,
            (1..=3, 0x0f) => 0b1001, // on or off
            _ => 0,
        }
    }

    /// Answer a command. Unknown ones get 0, as in other codecs.
    fn command(&mut self, command: u32) -> u32 {
        let (node, verb, data) = (command >> 20 & 0xff, command >> 8 & 0xfff, command & 0xff);
        let power = (node as usize).wrapping_sub(1);
        match (node, verb) {
            (_, 0xf00) => return self.parameter(node, data),
            (2, 0x200..=0x2ff) => self.format = command as u16,
            (2, 0xa00..=0xaff) => return self.format.into(),
            (2, 0x706) => self.stream = data as u8,
            (2, 0xf06) => return self.stream.into(),
            (3, 0x707) => self.output = data as u8 & 0xc0,
            (3, 0xf07) => return self.output.into(),
            (3, 0x70c) => self.amplifier = data as u8 & 0b111,
            (3, 0xf0c) => return self.amplifier.into(),
            (3, 0x708) => self.unsolicited = data as u8 & 0xbf,
            (3, 0xf08) => return self.unsolicited.into(),
            (3, 0xf02) if data == 0 => return 2,
            (3, 0xf09) => return ANY, // present
            (3, 0xf1c) => return Self::SPEAKERS,
            (1, 0xf20) => return Self::ID,
            (1..=3, 0x705) => self.power[power] = data as u8 & 0xf,
            (1..=3, 0xf05) => {
                let state = u32::from(self.power[power]);
                return state << 4 | state;
            }
            (1, 0x7ff) => *self = Self::default(),
            _ => (),
        }
        0
    }
}

/// Plays on the host what the stream reads.
struct Player {
    backend: Box<dyn AudioBackend>,
    generation: u64,
    next: u64,
    /// The format while the host plays.
    params: Option<StreamParams>,
    part: Vec<u8>,
    /// Number and size of the parts that the host has not taken yet.
    waiting: VecDeque<(u64, usize)>,
    /// Average time in seconds until the host plays what it gets.
    delay: Option<f64>,
}

impl Player {
    fn bytes_per_second(params: StreamParams) -> f64 {
        f64::from(params.rate_hz) * params.frame_bytes() as f64
    }

    /// Start, stop or change the format.
    fn set(&mut self, params: Option<StreamParams>) {
        if self.params == params {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        self.backend.send(match params {
            Some(params) => AudioCmd::Prepare { generation, params },
            None => AudioCmd::Release { generation },
        });
        if params.is_some() {
            self.backend.send(AudioCmd::Start { generation });
        }
        self.params = params;
        self.part.clear();
        self.waiting.clear();
        self.delay = None;
    }

    fn queued(&self) -> usize {
        self.waiting.iter().map(|(_, len)| len).sum()
    }

    fn play(&mut self, data: &[u8]) {
        let Some(params) = self.params else {
            return;
        };
        self.part.extend_from_slice(data);
        let rate = Self::bytes_per_second(params);
        if (self.part.len() as f64) < PART * rate {
            return;
        }
        let whole = self.part.len() / params.frame_bytes() * params.frame_bytes();
        let rest = self.part.split_off(whole);
        let pcm = std::mem::replace(&mut self.part, rest);
        if self.queued() as f64 > MAX_DELAY * rate {
            return;
        }
        self.waiting.push_back((self.next, pcm.len()));
        self.backend.send(AudioCmd::Write {
            generation: self.generation,
            seq: self.next,
            pcm,
        });
        self.next += 1;
    }

    /// See how far the host is.
    fn poll(&mut self) {
        while let Some(done) = self.backend.try_recv() {
            let Some(params) = self.params.filter(|_| done.generation == self.generation) else {
                continue;
            };
            while self.waiting.pop_front_if(|(n, _)| *n <= done.seq).is_some() {}
            let bytes = done.latency_bytes as usize + self.queued();
            let delay = bytes as f64 / Self::bytes_per_second(params);
            let average = self.delay.get_or_insert(delay);
            *average += (delay - *average) / 16.;
        }
    }

    /// How fast the stream has to run for a constant delay.
    fn speed(&self) -> f64 {
        let off = self
            .delay
            .map_or(0., |delay| (TARGET_DELAY - delay) / TARGET_DELAY);
        1. + (MAX_CORRECTION * off).clamp(-MAX_CORRECTION, MAX_CORRECTION)
    }
}

/// Bytes per second and per frame.
fn pace(format: u16) -> (f64, usize) {
    let base = if format & 1 << 14 != 0 {
        44_100
    } else {
        48_000
    };
    let (times, by) = (format >> 11 & 7, format >> 8 & 7);
    let rate = f64::from(base * (u32::from(times) + 1)) / f64::from(by + 1);
    let sample = match format >> 4 & 7 {
        0 => 1,
        1 => 2,
        _ => 4,
    };
    let frame = sample * (usize::from(format & 0xf) + 1);
    (rate * frame as f64, frame)
}

/// The format for the host, if it can play it.
fn params(format: u16, length: u32) -> Option<StreamParams> {
    let (bytes, frame) = pace(format);
    let rate = bytes / frame as f64;
    let channels = (format & 0xf) as u8 + 1;
    (format & 1 << 15 == 0 && channels <= 2 && rate.fract() == 0. && rate >= 8000.).then_some(())?;
    Some(StreamParams {
        // Fewer than 32 bits are in the upper part of 32 bits.
        format: match format >> 4 & 7 {
            1 => SampleFormat::S16,
            2..=4 => SampleFormat::S32,
            _ => return None,
        },
        rate_hz: rate as u32,
        channels,
        buffer_bytes: length,
        period_bytes: length / 2,
    })
}

saved! {
    struct Fields of Hda {
        control: u32,
        flushed: u32,
        wake: u32,
        found: u32,
        interrupts: u32,
        synchronize: u32,
        commands: u64,
        command_read: u8,
        command_write: u8,
        command_reset: bool,
        command_control: u32,
        responses: u64,
        response_write: u8,
        response_count: u32,
        response_control: u32,
        response_status: u32,
        immediate: [u32; 3],
        positions: u64,
        stream: Stream,
        codec: Codec,
        wall: u64,
    }
}

#[derive(Serialize, Deserialize)]
pub struct SavedHda {
    #[serde(with = "crate::state::array")]
    config: [u8; 256],
    fields: Fields,
}

pub struct Hda {
    function: Function,
    control: u32,
    flushed: u32,
    wake: u32,
    /// The controller has found the codec after a reset.
    found: u32,
    interrupts: u32,
    synchronize: u32,
    commands: u64,
    command_read: u8,
    command_write: u8,
    command_reset: bool,
    command_control: u32,
    responses: u64,
    response_write: u8,
    response_count: u32,
    response_control: u32,
    response_status: u32,
    /// A command without the rings, its response and its status.
    immediate: [u32; 3],
    /// Where the guest wants to find the position.
    positions: u64,
    stream: Stream,
    codec: Codec,
    /// Ticks of the wall clock at `clock`.
    wall: u64,
    /// The last look at the host's clock. Missing while the VM does not run.
    clock: Option<Instant>,
    /// Bytes that the stream should have read by now.
    due: f64,
    player: Player,
    /// Causes that the guest already got an interrupt for.
    notified: u32,
}

impl Hda {
    pub(crate) fn new(backend: Box<dyn AudioBackend>) -> Self {
        let mut function = Function::new(SLOT, 0x293e_8086, [0, 3, 4], 0x10, WINDOW);
        function.config[0x40] = 1; // HD Audio, not AC'97
        Self {
            function,
            control: 0,
            flushed: 0,
            wake: 0,
            found: 0,
            interrupts: 0,
            synchronize: 0,
            commands: 0,
            command_read: 0,
            command_write: 0,
            command_reset: false,
            command_control: 0,
            responses: 0,
            response_write: 0,
            response_count: 0,
            response_control: 0,
            response_status: 0,
            immediate: [0; 3],
            positions: 0,
            stream: Stream::default(),
            codec: Codec::default(),
            wall: 0,
            clock: None,
            due: 0.,
            player: Player {
                backend,
                generation: 0,
                next: 0,
                params: None,
                part: Vec::new(),
                waiting: VecDeque::new(),
                delay: None,
            },
            notified: 0,
        }
    }

    pub fn config(&mut self, offset: usize, width: u8, write: Option<u32>) -> u32 {
        self.function.access(offset, width, write)
    }

    pub fn offset(&self, gpa: u64, len: usize) -> Option<usize> {
        self.function.offset(gpa, len)
    }

    fn reset(&mut self) {
        self.player.set(None);
        let (wake, found) = (self.wake, self.found);
        let new = Fields {
            control: 0,
            flushed: 0,
            wake,
            found,
            interrupts: 0,
            synchronize: 0,
            commands: 0,
            command_read: 0,
            command_write: 0,
            command_reset: false,
            command_control: 0,
            responses: 0,
            response_write: 0,
            response_count: 0,
            response_control: 0,
            response_status: 0,
            immediate: [0; 3],
            positions: 0,
            stream: Stream::default(),
            codec: Codec::default(),
            wall: 0,
        };
        self.load_fields(new);
        self.due = 0.;
    }

    fn running(&self) -> bool {
        self.stream.control & RUN != 0
            && self.stream.length != 0
            && self.synchronize == 0
            && self.function.is_master()
    }

    /// Let the player do what the registers say.
    fn update_player(&mut self) {
        let number = self.stream.control >> 20 & 0xf;
        let connected = number != 0 && u32::from(self.codec.stream >> 4) == number;
        self.player.set(
            (self.running() && connected)
                .then(|| params(self.stream.format, self.stream.length))
                .flatten(),
        );
    }

    /// Move the stream to where it has to be now.
    fn advance(&mut self, ram: &Ram, now: Instant) {
        let before = self.clock.replace(now).unwrap_or(now);
        let elapsed = now.saturating_duration_since(before);
        self.wall += (elapsed.as_nanos() * u128::from(WALL_CLOCK) / 1_000_000_000) as u64;
        self.player.poll();
        if !self.running() {
            self.due = 0.;
            return;
        }
        let (rate, frame) = pace(self.stream.format);
        self.due += elapsed.min(MAX_STEP).as_secs_f64() * rate * self.player.speed();
        let bytes = self.due as usize / frame * frame;
        self.due -= bytes as f64;
        if let Err(error) = self.read(ram, bytes) {
            tracing::warn!(%error, "stopping an invalid sound stream");
            self.stream.control &= !RUN;
            self.stream.status |= BAD_LIST;
            self.update_player();
        }
    }

    /// Read this much from the guest's buffers.
    fn read(&mut self, ram: &Ram, mut bytes: usize) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let mut data = Vec::new();
        while bytes > 0 {
            let s = &mut self.stream;
            let entry: [u8; 16] = ram.read(s.list.wrapping_add(16 * u64::from(s.buffer)))?;
            let address = u64::from_le_bytes(entry[..8].try_into()?);
            let len = u32::from_le_bytes(entry[8..12].try_into()?);
            ensure!(s.offset < len, "empty sound buffer");
            let ring = s.length.saturating_sub(s.position).max(1);
            let part = (len - s.offset).min(ring).min(bytes as u32);
            data.resize(part as usize, 0);
            ram.get(address.wrapping_add(s.offset.into()), &mut data)?;
            self.player.play(&data);
            bytes -= part as usize;
            s.offset += part;
            s.position += part;
            if s.position >= s.length {
                s.position = 0;
            }
            if s.offset == len {
                s.offset = 0;
                s.buffer = match s.buffer >= s.last_buffer {
                    true => 0,
                    false => s.buffer + 1,
                };
                if entry[12] & 1 != 0 {
                    s.status |= COMPLETE;
                }
            }
        }
        if self.positions & 1 != 0 {
            ram.put(self.positions & !0x7f, &self.stream.position.to_le_bytes())?;
        }
        Ok(())
    }

    /// Let the codec answer what is in the guest's ring.
    fn run_commands(&mut self, ram: &Ram) -> Result<()> {
        const ON: u32 = 2;
        if self.command_control & self.response_control & ON == 0 || !self.function.is_master() {
            return Ok(());
        }
        while self.command_read != self.command_write {
            self.command_read = self.command_read.wrapping_add(1);
            let at = self.commands.wrapping_add(4 * u64::from(self.command_read));
            let command = u32::from_le_bytes(ram.read(at)?);
            // Nobody else is there to answer.
            if command >> 28 == 0 {
                let response = self.codec.command(command);
                self.response_write = self.response_write.wrapping_add(1);
                let at = self
                    .responses
                    .wrapping_add(8 * u64::from(self.response_write));
                ram.put(at, &u64::from(response).to_le_bytes())?;
                self.response_status |= 1;
            }
        }
        Ok(())
    }

    /// What has happened, no matter whether the guest wants to know.
    fn causes(&self) -> u32 {
        let mut causes = 0;
        if self.stream.status & self.stream.control & ENABLES != 0 {
            causes |= STREAM;
        }
        if self.response_status & self.response_control & 1 != 0 || self.found & self.wake != 0 {
            causes |= CONTROLLER;
        }
        causes
    }

    /// The causes that interrupt the guest.
    fn pending(&self) -> u32 {
        match self.interrupts & ANY {
            0 => 0,
            _ => self.causes() & self.interrupts,
        }
    }

    pub fn intx_asserted(&self) -> bool {
        self.function.uses_intx() && self.pending() != 0
    }

    fn notify(&mut self, sink: &dyn InterruptSink) {
        let pending = self.pending();
        if pending & !self.notified != 0 {
            self.function.notify(sink);
        }
        self.notified = pending;
    }

    fn read_register(&self, at: usize) -> u32 {
        let (s, half) = (&self.stream, |value: u64, at| {
            (value >> (8 * (at & 4))) as u32
        });
        match at {
            0x00 => CAPABILITIES | 1 << 24, // version 1.0
            0x04 => 0x001d_003c,            // the bandwidth of the link
            0x08 => self.control,
            0x0c => self.wake | self.found << 16,
            0x10 => self.flushed,
            0x18 => 0x0018_003c,
            0x20 => self.interrupts,
            0x24 => match self.causes() {
                0 => 0,
                causes => ANY | causes,
            },
            0x30 | 0x2030 => self.wall as u32,
            0x38 => self.synchronize,
            0x40 | 0x44 => half(self.commands, at),
            0x48 => {
                let read = match self.command_reset {
                    true => 0x8000,
                    false => self.command_read.into(),
                };
                read << 16 | u32::from(self.command_write)
            }
            0x4c => RING_SIZE << 16 | self.command_control,
            0x50 | 0x54 => half(self.responses, at),
            0x58 => self.response_count << 16 | u32::from(self.response_write),
            0x5c => RING_SIZE << 16 | self.response_status << 8 | self.response_control,
            0x60 | 0x64 | 0x68 => self.immediate[(at - 0x60) / 4],
            0x70 | 0x74 => half(self.positions, at),
            0x80 => (s.status | READY) << 24 | s.control,
            0x84 | 0x2084 => s.position,
            0x88 => s.length,
            0x8c => s.last_buffer.into(),
            0x90 => u32::from(s.format) << 16 | 0xbf, // the size of the FIFO
            0x98 | 0x9c => half(s.list, at),
            _ => 0,
        }
    }

    /// Write the bytes of a register that `mask` names.
    fn write_register(&mut self, at: usize, value: u32, mask: u32) {
        let old = self.read_register(at);
        let new = old & !mask | value & mask;
        // Writing 1 clears a bit of these.
        let clear = value & mask;
        let half = |old: u64, align: u64| match at & 4 {
            0 => (old & !0xffff_ffff | u64::from(new)) & !align,
            _ => old & 0xffff_ffff | u64::from(new) << 32,
        };
        match at {
            0x08 if new & CONTROL_RUNNING == 0 => self.reset(),
            0x08 => {
                if self.control & CONTROL_RUNNING == 0 {
                    self.found = 1;
                }
                self.control = new & CONTROL_WRITABLE;
                self.flushed |= new & CONTROL_FLUSH;
            }
            0x0c => {
                self.wake = new & 1;
                self.found &= !(clear >> 16);
            }
            // Nothing else reacts during a reset.
            _ if self.control & CONTROL_RUNNING == 0 => (),
            0x10 => self.flushed &= !clear,
            0x20 => self.interrupts = new & (ANY | CONTROLLER | STREAM),
            0x38 => self.synchronize = new & 1,
            0x40 | 0x44 => self.commands = half(self.commands, 0x7f),
            0x48 => {
                if mask >> 16 != 0 {
                    self.command_reset = value & ANY != 0;
                    if self.command_reset {
                        self.command_read = 0;
                    }
                }
                self.command_write = new as u8;
            }
            0x4c => self.command_control = new & 3,
            0x50 | 0x54 => self.responses = half(self.responses, 0x7f),
            0x58 => {
                if clear & 0x8000 != 0 {
                    self.response_write = 0;
                }
                self.response_count = new >> 16 & 0xff;
            }
            0x5c => {
                self.response_control = new & 7;
                self.response_status &= !(clear >> 8);
            }
            0x60 => self.immediate[0] = new,
            0x68 => {
                self.immediate[2] &= !(clear & 2);
                if clear & 1 != 0 && self.immediate[0] >> 28 == 0 {
                    self.immediate[1] = self.codec.command(self.immediate[0]);
                    self.immediate[2] = 2;
                }
            }
            0x70 | 0x74 => self.positions = half(self.positions, 0x7e),
            0x80 => {
                self.stream.status &= !(clear >> 24);
                if new & RESET != 0 {
                    self.stream = Stream {
                        control: RESET,
                        ..Stream::default()
                    };
                } else {
                    self.stream.control = new & STREAM_WRITABLE;
                }
            }
            0x88 => self.stream.length = new,
            0x8c => self.stream.last_buffer = new as u8,
            0x90 => self.stream.format = (new >> 16) as u16,
            0x98 | 0x9c => self.stream.list = half(self.stream.list, 0x7f),
            _ => (),
        }
    }

    pub fn mmio(
        &mut self,
        ram: &Ram,
        at: usize,
        data: &mut [u8],
        write: bool,
        sink: &dyn InterruptSink,
    ) {
        self.advance(ram, Instant::now());
        let mut done = 0;
        while done < data.len() {
            let (register, first) = ((at + done) & !3, (at + done) & 3);
            let len = (4 - first).min(data.len() - done);
            let part = &mut data[done..done + len];
            if write {
                let (mut value, mut mask) = ([0; 4], [0; 4]);
                value[first..first + len].copy_from_slice(part);
                mask[first..first + len].fill(0xff);
                let [value, mask] = [value, mask].map(u32::from_le_bytes);
                self.write_register(register, value, mask);
            } else {
                let value = self.read_register(register).to_le_bytes();
                part.copy_from_slice(&value[first..first + len]);
            }
            done += len;
        }
        if write {
            if let Err(error) = self.run_commands(ram) {
                tracing::warn!(%error, "stopping an invalid sound codec ring");
                self.command_control = 0;
            }
            self.update_player();
        }
        self.notify(sink);
    }

    pub fn poll(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        self.advance(ram, Instant::now());
        self.update_player();
        self.notify(sink);
    }

    /// Stop playing until the next `poll`.
    pub fn quiesce(&mut self) {
        self.player.set(None);
        self.clock = None;
    }

    pub fn save(&self) -> SavedHda {
        SavedHda {
            config: self.function.config,
            fields: self.save_fields(),
        }
    }

    pub fn restore(&mut self, saved: SavedHda) {
        self.function.config = saved.config;
        self.load_fields(saved.fields);
        self.clock = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{function::MSI, ioapic::TestSink, sound::AudioDone, state::reload};
    use std::sync::{Arc, Mutex};

    const AT: u64 = 0xc000_0000;
    const COMMANDS: u64 = 0x1_0000;
    const RESPONSES: u64 = 0x1_1000;
    const LIST: u64 = 0x1_2000;
    const POSITIONS: u64 = 0x1_3000;
    const SOUND: u64 = 0x2_0000;
    /// 48 kHz, 16 bits, stereo.
    const CD: u16 = 0x11;
    const STREAM_ON: u32 = 1 << 20 | RUN | ENABLES;

    #[derive(Default)]
    struct Output {
        commands: Vec<AudioCmd>,
        done: VecDeque<AudioDone>,
    }
    struct Mock(Arc<Mutex<Output>>);
    impl AudioBackend for Mock {
        fn send(&mut self, cmd: AudioCmd) {
            self.0.lock().unwrap().commands.push(cmd);
        }
        fn try_recv(&mut self) -> Option<AudioDone> {
            self.0.lock().unwrap().done.pop_front()
        }
    }

    struct Guest {
        ram: Ram,
        dev: Hda,
        sink: TestSink,
        output: Arc<Mutex<Output>>,
        now: Instant,
    }
    impl Guest {
        /// A guest whose driver has found the codec.
        fn new() -> Self {
            let output = Arc::new(Mutex::new(Output::default()));
            let mut dev = Hda::new(Box::new(Mock(output.clone())));
            dev.config(0x10, 4, Some(AT as u32));
            dev.config(4, 2, Some(6));
            let mut guest = Self {
                ram: Ram::new(1 << 20).unwrap(),
                dev,
                sink: TestSink::new(),
                output,
                now: Instant::now(),
            };
            guest.write(0x08, 4, 1);
            guest
        }
        fn write(&mut self, at: usize, width: usize, value: u32) {
            let offset = self.dev.offset(AT + at as u64, width).unwrap();
            // The registers do not wait for the time of the test.
            let clock = self.dev.clock.take();
            let data = &mut value.to_le_bytes()[..width];
            self.dev.mmio(&self.ram, offset, data, true, &self.sink);
            self.dev.clock = clock;
        }
        fn read(&mut self, at: usize, width: usize) -> u32 {
            let offset = self.dev.offset(AT + at as u64, width).unwrap();
            let clock = self.dev.clock.take();
            let mut data = [0; 4];
            let part = &mut data[..width];
            self.dev.mmio(&self.ram, offset, part, false, &self.sink);
            self.dev.clock = clock;
            u32::from_le_bytes(data)
        }
        fn rings(&mut self) {
            for (at, value) in [(0x40, COMMANDS), (0x50, RESPONSES)] {
                self.write(at, 4, value as u32);
            }
            self.write(0x4c, 1, 2);
            self.write(0x5c, 1, 3);
        }
        fn command(&mut self, node: u32, verb: u32) -> u32 {
            let next = self.read(0x48, 2) as u8;
            let next = next.wrapping_add(1);
            let command = (node << 20 | verb).to_le_bytes();
            let at = COMMANDS + 4 * u64::from(next);
            self.ram.put(at, &command).unwrap();
            self.write(0x48, 2, next.into());
            let at = RESPONSES + 8 * u64::from(self.read(0x58, 2));
            u32::from_le_bytes(self.ram.read(at).unwrap())
        }
        /// Buffers of 480 frames, each filled with its number. The last one
        /// interrupts.
        fn play(&mut self, buffers: u8) {
            self.rings();
            self.command(2, 0x706 << 8 | 0x10);
            for i in 0..buffers {
                let at = SOUND + 1920 * u64::from(i);
                self.ram.put(at, &[i + 1; 1920]).unwrap();
                let mut entry = [0; 16];
                entry[..8].copy_from_slice(&at.to_le_bytes());
                entry[8..12].copy_from_slice(&1920u32.to_le_bytes());
                entry[12] = u8::from(i + 1 == buffers);
                let at = LIST + 16 * u64::from(i);
                self.ram.put(at, &entry).unwrap();
            }
            self.write(0x70, 4, POSITIONS as u32 | 1);
            self.write(0x88, 4, 1920 * u32::from(buffers));
            self.write(0x8c, 2, u32::from(buffers) - 1);
            self.write(0x92, 2, CD.into());
            self.write(0x98, 4, LIST as u32);
            self.write(0x80, 4, STREAM_ON);
            self.dev.clock = Some(self.now);
        }
        fn wait(&mut self, time: Duration) {
            self.now += time;
            self.dev.advance(&self.ram, self.now);
            self.dev.notify(&self.sink);
        }
        fn sound(&self) -> Vec<u8> {
            let output = self.output.lock().unwrap();
            let part = |c: &AudioCmd| match c {
                AudioCmd::Write { pcm, .. } => pcm.clone(),
                _ => Vec::new(),
            };
            output.commands.iter().flat_map(part).collect()
        }
    }

    #[test]
    fn a_driver_finds_the_speakers() {
        let mut guest = Guest::new();
        assert_eq!(guest.dev.config(0, 4, None), 0x293e_8086);
        assert_eq!(guest.dev.config(8, 4, None) >> 8, 0x04_0300);
        guest.dev.config(0x10, 4, Some(u32::MAX));
        assert_eq!(guest.dev.config(0x10, 4, None), !(WINDOW - 1));
        guest.dev.config(0x10, 4, Some(AT as u32));
        assert_eq!(guest.read(0, 2) >> 12, 1);
        assert_eq!(guest.read(0x0e, 2), 1);
        guest.write(0x0e, 2, 1);
        assert_eq!(guest.read(0x0e, 2), 0);
        guest.rings();
        let mut get = |node: u32, parameter: u32| guest.command(node, 0xf0000 | parameter);
        assert_eq!(get(0, 0), Codec::ID);
        let function = get(0, 4) >> 16;
        assert_eq!((function, get(function, 5) & 0xff), (1, 1));
        let nodes = get(function, 4);
        let (first, count) = (nodes >> 16, nodes & 0xff);
        let kinds: Vec<u32> = (first..first + count)
            .map(|node| get(node, 9) >> 20 & 0xf)
            .collect();
        assert_eq!(kinds, [0, 4]);
        // The speakers get their sound from the converter.
        assert_eq!(get(3, 0xe), 1);
        assert_eq!(guest.command(3, 0xf0200), 2);
        assert_eq!(guest.command(3, 0xf1c00), Codec::SPEAKERS);
        guest.command(2, 0x2_0000 | u32::from(CD));
        assert_eq!(guest.command(2, 0xa_0000), u32::from(CD));
        guest.command(1, 0x70503);
        assert_eq!(guest.command(1, 0xf0500), 0x33);
        // The same without the rings.
        guest.write(0x60, 4, 0xf0000);
        guest.write(0x68, 2, 1);
        assert_eq!((guest.read(0x68, 2), guest.read(0x64, 4)), (2, Codec::ID));
        // Nothing answers behind other addresses.
        guest.write(0x68, 2, 2);
        guest.write(0x60, 4, 0x100f_0000);
        guest.write(0x68, 2, 1);
        assert_eq!(guest.read(0x68, 2), 0);
    }

    #[test]
    fn rings_start_again() {
        let mut guest = Guest::new();
        guest.rings();
        for _ in 0..600 {
            assert_eq!(guest.command(0, 0xf0000), Codec::ID);
        }
        guest.write(0x4c, 1, 0);
        guest.write(0x4a, 2, 0x8000);
        assert_eq!(guest.read(0x4a, 2), 0x8000);
        guest.write(0x4a, 2, 0);
        assert_eq!(guest.read(0x4a, 2), 0);
        guest.write(0x58, 2, 0x8000);
        assert_eq!(guest.read(0x58, 2), 0);
        // A reset brings back everything.
        guest.write(0x08, 4, 0);
        assert_eq!((guest.read(0x08, 4), guest.read(0x40, 4)), (0, 0));
        guest.write(0x40, 4, 0x1000);
        guest.write(0x08, 4, 1);
        assert_eq!((guest.read(0x40, 4), guest.read(0x0e, 2)), (0, 1));
    }

    #[test]
    fn the_stream_plays_at_the_pace_of_the_clock() {
        let mut guest = Guest::new();
        guest.play(3);
        let wanted = StreamParams {
            format: SampleFormat::S16,
            rate_hz: 48_000,
            channels: 2,
            buffer_bytes: 5760,
            period_bytes: 2880,
        };
        assert_eq!(guest.dev.player.params, Some(wanted));
        for step in 1..=29 {
            guest.wait(Duration::from_millis(1));
            let position = guest.read(0x84, 4);
            assert!(position.abs_diff(192 * step) <= 4, "{position} {step}");
            let shared = u32::from_le_bytes(guest.ram.read(POSITIONS).unwrap());
            assert_eq!(shared, position);
        }
        assert_eq!(guest.read(0x83, 1), READY);
        guest.wait(Duration::from_millis(2));
        assert_eq!(guest.read(0x83, 1), READY | COMPLETE);
        assert!(guest.read(0x84, 4).abs_diff(192) <= 4);
        guest.wait(Duration::from_millis(14));
        let sound = guest.sound();
        let expected = |i: usize| (i / 1920 % 3) as u8 + 1;
        assert!(sound.len() > 7600);
        assert!(sound.iter().enumerate().all(|(i, &b)| b == expected(i)));

        // The guest does not see the time in which the host was busy.
        let before = guest.read(0x84, 4);
        guest.wait(Duration::from_secs(3));
        let moved = (guest.read(0x84, 4) + 5760 - before) % 5760;
        assert!(moved.abs_diff(192 * 20) <= 4, "{moved}");

        // Pause and stop.
        guest.write(0x80, 1, ENABLES);
        let before = guest.read(0x84, 4);
        guest.wait(Duration::from_millis(5));
        assert_eq!(guest.read(0x84, 4), before);
        assert_eq!(guest.dev.player.params, None);
        guest.write(0x80, 1, RESET);
        assert_eq!(guest.read(0x80, 1), RESET);
        guest.write(0x80, 1, 0);
        assert_eq!((guest.read(0x84, 4), guest.read(0x88, 4)), (0, 0));
    }

    #[test]
    fn interrupts_as_a_line_and_as_a_message() {
        let mut guest = Guest::new();
        guest.play(1);
        guest.write(0x5d, 1, 5);
        let wait = |guest: &mut Guest| {
            guest.now += Duration::from_millis(11);
            guest.wait(Duration::ZERO);
        };
        wait(&mut guest);
        assert!(!guest.dev.intx_asserted());
        guest.write(0x20, 4, ANY | STREAM);
        assert!(guest.dev.intx_asserted());
        assert_eq!(guest.read(0x24, 4), ANY | STREAM);
        guest.write(0x83, 1, 0x1c);
        assert!(!guest.dev.intx_asserted());

        guest.dev.config(MSI + 4, 4, Some(0xfee0_1000));
        guest.dev.config(MSI + 12, 2, Some(0x41));
        guest.dev.config(MSI + 2, 2, Some(1));
        let sent = |guest: &Guest| guest.sink.take().len();
        for _ in 0..3 {
            wait(&mut guest);
            assert!(!guest.dev.intx_asserted());
            assert_eq!(sent(&guest), 1);
            // Nothing new happens until the guest has seen this one.
            guest.write(0x08, 4, 1);
            assert_eq!(sent(&guest), 0);
            guest.write(0x83, 1, 4);
        }
        // The rings have their own interrupt.
        guest.write(0x20, 4, ANY | CONTROLLER);
        guest.command(0, 0xf0000);
        assert_eq!((sent(&guest), guest.read(0x5d, 1)), (1, 1));
    }

    /// The host plays 0.1% slower or faster than the guest's clock runs, and
    /// takes sound from time to time.
    #[test]
    fn the_delay_stays_small() {
        for drift in [0.999, 1.001] {
            let mut guest = Guest::new();
            guest.play(4);
            let (mut played, mut taken, mut seen) = (0f64, 0usize, 0);
            for ms in 1..=60_000 {
                guest.wait(Duration::from_millis(1));
                if ms % 10 != 0 {
                    continue;
                }
                let mut output = guest.output.lock().unwrap();
                for command in output.commands.split_off(seen.min(2)) {
                    if let AudioCmd::Write {
                        generation,
                        seq,
                        pcm,
                    } = command
                    {
                        taken += pcm.len();
                        output.done.push_back(AudioDone {
                            generation,
                            seq,
                            latency_bytes: (taken as f64 - played).max(0.) as u32,
                        });
                    }
                }
                seen = 2;
                played = (played + 1920. * drift).min(taken as f64);
                let queued = (taken as f64 - played) / 192.;
                if ms > 20_000 {
                    assert!((5.0..35.).contains(&queued), "{drift} {ms} {queued}");
                }
            }
        }
    }

    #[test]
    fn playback_continues_after_a_save() {
        let mut guest = Guest::new();
        guest.play(4);
        guest.wait(Duration::from_millis(5));
        let position = guest.read(0x84, 4);
        guest.dev.quiesce();
        let last = guest.output.lock().unwrap().commands.pop();
        assert!(matches!(last, Some(AudioCmd::Release { .. })));
        let saved = reload(guest.dev.save());
        let mut resumed = Guest::new();
        resumed.dev.restore(saved);
        let page: [u8; 0x4000] = guest.ram.read(COMMANDS).unwrap();
        resumed.ram.put(COMMANDS, &page).unwrap();
        assert_eq!(resumed.read(0x84, 4), position);
        resumed.dev.poll(&resumed.ram, &resumed.sink);
        let commands = &resumed.output.lock().unwrap().commands;
        assert!(matches!(
            commands[..],
            [AudioCmd::Prepare { .. }, AudioCmd::Start { .. }]
        ));
    }

    #[test]
    fn formats_of_the_link() {
        let of = |format| params(format, 4).map(|p| (p.rate_hz, p.format, p.channels));
        assert_eq!(of(0x0011), Some((48_000, SampleFormat::S16, 2)));
        assert_eq!(of(0x4031), Some((44_100, SampleFormat::S32, 2)));
        assert_eq!(of(0x0840), Some((96_000, SampleFormat::S32, 1)));
        assert_eq!(of(0x0511), Some((8_000, SampleFormat::S16, 2)));
        // Compressed, surround, 8 bits, and 48000 / 7 Hz.
        for format in [0x8011, 0x0015, 0x0001, 0x0611] {
            assert_eq!(of(format), None, "{format:#x}");
        }
        assert_eq!(pace(0x4031), (352_800., 8));
    }

    #[test]
    fn hostile_registers_do_no_harm() {
        // Empty buffers, and buffers outside the memory.
        for entry in [[0; 16], [0xff; 16]] {
            let mut guest = Guest::new();
            guest.play(2);
            guest.ram.put(LIST, &entry).unwrap();
            guest.wait(Duration::from_millis(5));
            assert_eq!(guest.read(0x83, 1), READY | BAD_LIST);
            assert_eq!(guest.read(0x80, 1) & RUN, 0);
            assert_eq!(guest.dev.player.params, None);
        }
        // Lists and rings at the end of the address space.
        let mut guest = Guest::new();
        guest.play(2);
        (guest.dev.stream.list, guest.dev.stream.buffer) = (!0x7f, 255);
        guest.wait(Duration::from_millis(5));
        assert_eq!(guest.read(0x80, 1) & RUN, 0);
        (guest.dev.commands, guest.dev.responses) = (!0x7f, !0x7f);
        (guest.dev.command_read, guest.dev.command_write) = (254, 0);
        guest.write(0x4c, 1, 2);
        assert_eq!(guest.dev.command_control, 0);
        let mut seed = 1u64;
        let mut random = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            seed >> 33
        };
        for _ in 0..20 {
            let mut guest = Guest::new();
            guest.play(4);
            for _ in 0..3000 {
                let at = match random() % 4 {
                    0 => random() as usize % 0x3ff8,
                    _ => random() as usize % 0xa0,
                };
                let width = 1 << (random() % 3);
                match random() % 3 {
                    0 => drop(guest.read(at, width)),
                    1 => guest.write(at, width, random() as u32),
                    _ => guest.write(at, width, random() as u32 & 0x1_ffff),
                }
                guest.wait(Duration::from_millis(random() % 30));
            }
        }
    }
}
