//! A TPM 2.0 with the standard "command response buffer" interface, at the same
//! address as in QEMU. The firmware measures what it starts, and the guest can
//! bind the key of an encrypted disk to that.
//!
//! Microsoft's reference implementation does the actual work. It keeps its
//! state in global variables, so a process can only have one.
use crate::lock;
use anyhow::{Context, Result, anyhow, ensure};
use bluevm_core::{TpmFile, secret};
use ms_tpm_20_ref::{DynResult, InitKind, MsTpm20RefPlatform, PlatformCallbacks};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        mpsc::{Receiver, Sender, TryRecvError, channel},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub const BASE: u64 = 0xfed4_0000;
pub const SIZE: usize = 4096;
/// Start of the registers for commands, which the ACPI table names.
pub const CONTROL: u64 = BASE + 0x40;
/// Commands and their answers.
const BUFFER: usize = 0x80;
const BUFFER_SIZE: usize = SIZE - BUFFER;
/// No answer of the TPM is longer.
const LONGEST: usize = 4096;
/// In front of every command and answer: kind, length and code.
const HEAD: usize = 10;

/// What the guest sees and changes.
#[derive(Clone, Serialize, Deserialize)]
struct Registers {
    /// The guest has asked for the TPM.
    granted: bool,
    idle: bool,
    buffer: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
pub struct SavedTpm {
    registers: Registers,
    /// The time that the TPM has measured.
    time: Duration,
    /// Which contents of its file belong to `state`.
    #[serde(with = "crate::state::array")]
    file: secret::Tag,
    /// Everything else, as the library wants it.
    state: Vec<u8>,
}

pub struct Tpm {
    registers: Registers,
    /// A command that the TPM still works on.
    running: bool,
    commands: Option<Sender<Vec<u8>>>,
    answers: Receiver<Vec<u8>>,
    engine: Arc<Mutex<Engine>>,
    worker: Option<JoinHandle<()>>,
}

impl Tpm {
    /// Switch it on, as after a reset of the computer.
    pub fn start(file: &Path) -> Result<Self> {
        let engine = Engine::start(file).context("start the TPM")?;
        let engine = Arc::new(Mutex::new(engine));
        let (commands, received) = channel::<Vec<u8>>();
        let (send, answers) = channel();
        let shared = engine.clone();
        // Creating a key can take seconds.
        let worker = std::thread::Builder::new()
            .name("bluevm-tpm".into())
            .spawn(move || {
                for command in received {
                    let answer = lock(&shared).run(command);
                    if send.send(answer).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            registers: Registers {
                granted: false,
                idle: true,
                buffer: vec![0; BUFFER_SIZE],
            },
            running: false,
            commands: Some(commands),
            answers,
            engine,
            worker: Some(worker),
        })
    }

    pub fn contains(gpa: u64) -> bool {
        (BASE..BASE + SIZE as u64).contains(&gpa)
    }

    /// Show the answer to the last command, once there is one.
    fn finish(&mut self, wait: bool) {
        if !self.running {
            return;
        }
        let answer = if wait {
            self.answers.recv().map_err(|_| TryRecvError::Disconnected)
        } else {
            self.answers.try_recv()
        };
        let answer = match answer {
            Ok(answer) => answer,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                tracing::error!("the TPM has failed");
                failure(FAILURE)
            }
        };
        self.running = false;
        self.registers.buffer[..answer.len()].copy_from_slice(&answer);
    }

    /// The register at this multiple of 4.
    fn register(&self, at: usize) -> u32 {
        let registers = &self.registers;
        match at {
            // State of the only locality: valid, active, no secure launch.
            0x00 => 0x81 | u32::from(registers.granted) << 1,
            0x0c => registers.granted.into(),
            // CRB is the only interface, with one locality and 64-byte writes.
            0x30 => 1 | 1 << 4 | 3 << 11 | 1 << 14 | 1 << 17,
            // Vendor and device. Nobody depends on them.
            0x34 => 0x1af4,
            0x44 => u32::from(registers.idle) << 1,
            0x4c => self.running.into(),
            0x58 | 0x64 => BUFFER_SIZE as u32,
            0x5c | 0x68 => BASE as u32 + BUFFER as u32,
            _ => 0,
        }
    }

    pub fn mmio(&mut self, gpa: u64, data: &mut [u8], write: bool) {
        self.finish(false);
        let at = (gpa - BASE) as usize;
        if at >= BUFFER {
            // The guest must not touch the buffer while a command runs.
            let end = (at - BUFFER + data.len()).min(BUFFER_SIZE);
            let buffer = &mut self.registers.buffer[at - BUFFER..end];
            let (data, rest) = data.split_at_mut(buffer.len());
            if !write {
                data.copy_from_slice(buffer);
                rest.fill(0xff);
            } else if !self.running {
                buffer.copy_from_slice(data);
            }
        } else if write {
            for (i, part) in data.chunks(4).enumerate() {
                let mut value = [0; 4];
                value[..part.len()].copy_from_slice(part);
                self.set(at + i * 4, u32::from_le_bytes(value));
            }
        } else {
            for (i, byte) in data.iter_mut().enumerate() {
                let at = at + i;
                *byte = self.register(at & !3).to_le_bytes()[at % 4];
            }
        }
    }

    fn set(&mut self, at: usize, value: u32) {
        match (at, value) {
            (0x08, 1) => self.registers.granted = true,
            (0x08, 2) => self.registers.granted = false,
            (0x40, 1) => self.registers.idle = false,
            (0x40, 2) => self.registers.idle = true,
            (0x4c, 1) if self.registers.granted && !self.running => {
                let command = self.registers.buffer.clone();
                // `finish` notices if the thread is gone.
                let _ = self.commands.as_ref().map(|c| c.send(command));
                self.running = true;
            }
            // A TPM may ignore a request to cancel a command, and then answers
            // it as usual.
            _ => (),
        }
    }

    /// Finish the current command.
    pub fn quiesce(&mut self) {
        self.finish(true);
    }

    /// Everything but its file. Quiesce it first.
    pub fn save(&self) -> SavedTpm {
        let engine = lock(&self.engine);
        SavedTpm {
            registers: self.registers.clone(),
            time: engine.clock().elapsed(),
            file: lock(&engine.file).tag(),
            state: engine.platform.save_state(),
        }
    }

    /// Continue as saved. The TPM must have the file that it had then.
    pub fn restore(&mut self, saved: SavedTpm) -> Result<()> {
        ensure!(
            saved.registers.buffer.len() == BUFFER_SIZE,
            "the saved TPM is damaged"
        );
        let mut engine = lock(&self.engine);
        ensure!(
            lock(&engine.file).tag() == saved.file,
            "the TPM has changed since the VM was suspended"
        );
        *lock(&engine.clock) = Clock {
            before: saved.time,
            since: Instant::now(),
        };
        engine
            .platform
            .restore_state(saved.state)
            .context("continue with the TPM as saved")?;
        self.registers = saved.registers;
        Ok(())
    }

    /// Write to this copy of the file from now on.
    pub fn move_to(&mut self, file: &Path) -> Result<()> {
        lock(&lock(&self.engine).file).move_to(file)
    }
}

impl Drop for Tpm {
    fn drop(&mut self) {
        // The next one can only start when nothing uses the library any more.
        self.commands = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// The TPM can no longer do anything.
const FAILURE: u32 = 0x101;
const WRONG_SIZE: u32 = 0x142;

/// An answer with nothing but an error.
fn failure(code: u32) -> Vec<u8> {
    let mut answer = vec![0x80, 1, 0, 0, 0, HEAD as u8];
    answer.extend(code.to_be_bytes());
    answer
}

struct Clock {
    /// Time before the VM was suspended.
    before: Duration,
    since: Instant,
}
impl Clock {
    fn elapsed(&self) -> Duration {
        self.before + self.since.elapsed()
    }
}

/// The library with its file.
struct Engine {
    platform: MsTpm20RefPlatform,
    file: Arc<Mutex<TpmFile>>,
    clock: Arc<Mutex<Clock>>,
    /// Last, so that the library is free before the next one gets it.
    _only: Only,
}

impl Engine {
    fn start(path: &Path) -> Result<Self> {
        let only = Only::one()?;
        let (file, memory) = TpmFile::open(path)?;
        let file = Arc::new(Mutex::new(file));
        let clock = Arc::new(Mutex::new(Clock {
            before: Duration::ZERO,
            since: Instant::now(),
        }));
        let host = Host {
            file: file.clone(),
            clock: clock.clone(),
        };
        let kind = match memory {
            Some(memory) => InitKind::ColdInitWithPersistentState {
                nvmem_blob: memory.into(),
            },
            None => InitKind::ColdInitWithSize(bluevm_core::TPM_MEMORY),
        };
        Ok(Self {
            platform: MsTpm20RefPlatform::initialize(Box::new(host), kind)?,
            file,
            clock,
            _only: only,
        })
    }

    fn clock(&self) -> std::sync::MutexGuard<'_, Clock> {
        lock(&self.clock)
    }

    fn run(&mut self, mut command: Vec<u8>) -> Vec<u8> {
        let size = u32::from_be_bytes(command[2..6].try_into().unwrap()) as usize;
        if !(HEAD..=command.len()).contains(&size) {
            return failure(WRONG_SIZE);
        }
        let word = |data: &[u8]| u32::from_be_bytes(data[6..HEAD].try_into().unwrap());
        let code = word(&command);
        let since = Instant::now();
        tracing::trace!("TPM command {code:#x}");
        let mut answer = vec![0; LONGEST];
        match self.platform.execute_command(&mut command, &mut answer) {
            Ok(len) if (HEAD..=BUFFER_SIZE).contains(&len) => {
                answer.truncate(len);
                let result = word(&answer);
                tracing::debug!(time = ?since.elapsed(), "TPM command {code:#x}: {result:#x}");
                answer
            }
            result => {
                tracing::error!(?result, "the TPM could not answer");
                failure(FAILURE)
            }
        }
    }
}

/// What the library needs of the host.
struct Host {
    file: Arc<Mutex<TpmFile>>,
    clock: Arc<Mutex<Clock>>,
}

impl PlatformCallbacks for Host {
    /// Without the new memory on the drive, the TPM fails until the next start.
    fn commit_nv_state(&mut self, state: &[u8]) -> DynResult<()> {
        let result = lock(&self.file).write(state);
        result.map_err(|error| {
            tracing::error!("{error:#}");
            format!("{error:#}").into()
        })
    }

    fn get_crypt_random(&mut self, data: &mut [u8]) -> DynResult<usize> {
        secret::random(data).map_err(|error| format!("{error:#}"))?;
        Ok(data.len())
    }

    fn monotonic_timer(&mut self) -> Duration {
        lock(&self.clock).elapsed()
    }

    fn get_unique_value(&self) -> &'static [u8] {
        b"BlueVM"
    }
}

/// Permission to use the library.
struct Only;
static IN_USE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

impl Only {
    /// Wait for the previous user. Except in tests there should be none.
    fn one() -> Result<Self> {
        let (used, free) = &IN_USE;
        let (mut used, _) = free
            .wait_timeout_while(lock(used), Duration::from_secs(60), |used| *used)
            .unwrap_or_else(PoisonError::into_inner);
        if *used {
            return Err(anyhow!("another TPM is in use"));
        }
        *used = true;
        Ok(Self)
    }
}

impl Drop for Only {
    fn drop(&mut self) {
        *lock(&IN_USE.0) = false;
        IN_USE.1.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCALITY: u64 = BASE + 8;
    const REQUEST: u64 = BASE + 0x40;
    const STATUS: u64 = BASE + 0x44;
    const CANCEL: u64 = BASE + 0x48;
    const START: u64 = BASE + 0x4c;
    const DATA: u64 = BASE + BUFFER as u64;

    /// A session without a password.
    const SESSION: &str = "00000009 40000009 0000 00 0000";
    const INDEX: &str = "01500001";

    fn hex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text.bytes().filter(|c| *c != b' ').collect();
        let byte = |two: &[u8]| u8::from_str_radix(str::from_utf8(two).unwrap(), 16).unwrap();
        digits.chunks(2).map(byte).collect()
    }

    fn command(kind: u16, code: u32, body: &str) -> Vec<u8> {
        let body = hex(body);
        let size = (HEAD + body.len()) as u32;
        let mut command = kind.to_be_bytes().to_vec();
        command.extend(size.to_be_bytes());
        command.extend(code.to_be_bytes());
        command.extend(body);
        command
    }

    fn plain(code: u32, body: &str) -> Vec<u8> {
        command(0x8001, code, body)
    }

    fn startup() -> Vec<u8> {
        plain(0x144, "0000")
    }

    fn read_pcr() -> Vec<u8> {
        plain(0x17e, "00000001 000b 03 800000")
    }

    fn extend_pcr() -> Vec<u8> {
        let digest = "11".repeat(32);
        let body = format!("00000007 {SESSION} 00000001 000b {digest}");
        command(0x8002, 0x182, &body)
    }

    /// The usual RSA storage key, which depends on the permanent memory.
    fn create_primary() -> Vec<u8> {
        let template =
            "0004 0000 0000 001a 0001 000b 00030472 0000 0006 0080 0043 0010 0800 00000000 0000";
        let body = format!("40000001 {SESSION} {template} 0000 00000000");
        command(0x8002, 0x131, &body)
    }

    fn define_nv() -> Vec<u8> {
        let public = format!("000e {INDEX} 000b 02060006 0000 0008");
        command(0x8002, 0x12a, &format!("40000001 {SESSION} 0000 {public}"))
    }

    fn write_nv(value: &str) -> Vec<u8> {
        let body = format!("{INDEX} {INDEX} {SESSION} 0008 {value} 0000");
        command(0x8002, 0x137, &body)
    }

    fn read_nv() -> Vec<u8> {
        let body = format!("{INDEX} {INDEX} {SESSION} 0008 0000");
        command(0x8002, 0x14e, &body)
    }

    impl Tpm {
        fn read(&mut self, gpa: u64) -> u32 {
            let mut data = [0; 4];
            self.mmio(gpa, &mut data, false);
            u32::from_le_bytes(data)
        }

        fn write(&mut self, gpa: u64, value: u32) {
            self.mmio(gpa, &mut value.to_le_bytes(), true);
        }

        fn send(&mut self, command: &[u8]) {
            self.write(LOCALITY, 1);
            self.write(REQUEST, 1);
            for (i, part) in command.chunks(8).enumerate() {
                self.mmio(DATA + i as u64 * 8, &mut part.to_vec(), true);
            }
            self.write(START, 1);
        }

        /// Error code and the whole answer.
        fn answer(&mut self) -> (u32, Vec<u8>) {
            let since = Instant::now();
            while self.read(START) != 0 {
                assert!(since.elapsed() < Duration::from_secs(60), "no answer");
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut answer = vec![0; BUFFER_SIZE];
            for (i, part) in answer.chunks_mut(4).enumerate() {
                self.mmio(DATA + i as u64 * 4, part, false);
            }
            let size = u32::from_be_bytes(answer[2..6].try_into().unwrap());
            answer.truncate(size as usize);
            (
                u32::from_be_bytes(answer[6..10].try_into().unwrap()),
                answer,
            )
        }

        fn ask(&mut self, command: &[u8]) -> (u32, Vec<u8>) {
            self.send(command);
            self.answer()
        }

        #[track_caller]
        fn run(&mut self, command: &[u8]) -> Vec<u8> {
            let (code, answer) = self.ask(command);
            assert_eq!(code, 0, "{command:02x?}");
            answer
        }
    }

    fn new(dir: &Path) -> Result<std::path::PathBuf> {
        let path = dir.join("tpm.bin");
        TpmFile::create(&path)?;
        Ok(path)
    }

    #[test]
    fn guests_use_it_through_its_registers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut tpm = Tpm::start(&new(dir.path())?)?;
        // What Linux, Windows and OVMF check before they use it.
        assert_eq!(tpm.read(BASE), 0x81);
        assert_eq!(tpm.read(BASE + 0x30) & 0xf, 1);
        assert_eq!(tpm.read(BASE + 0x58), BUFFER_SIZE as u32);
        let mut address = [0; 8];
        tpm.mmio(BASE + 0x68, &mut address, false);
        assert_eq!(u64::from_le_bytes(address), DATA);
        assert_eq!(tpm.read(STATUS), 2);
        // Without the locality, nothing starts.
        tpm.write(START, 1);
        assert_eq!(tpm.read(START), 0);
        tpm.write(LOCALITY, 1);
        assert_eq!((tpm.read(BASE), tpm.read(BASE + 0xc)), (0x83, 1));
        tpm.write(REQUEST, 1);
        assert_eq!((tpm.read(REQUEST), tpm.read(STATUS)), (0, 0));

        tpm.run(&startup());
        assert_eq!(tpm.run(&plain(0x17b, "0010")).len(), 28);
        // This takes long enough to disturb it. The guest gets the answer
        // anyway, and never a part of it.
        tpm.send(&create_primary());
        let before = tpm.registers.buffer.clone();
        if tpm.read(START) == 1 {
            tpm.write(CANCEL, 1);
            tpm.write(START, 1);
            tpm.write(DATA, 0);
            assert!(!tpm.running || tpm.registers.buffer == before);
        }
        let (code, answer) = tpm.answer();
        assert!(code == 0 && answer.len() > 300);
        tpm.write(CANCEL, 0);
        tpm.run(&read_pcr());
        tpm.write(REQUEST, 2);
        tpm.write(LOCALITY, 2);
        assert_eq!((tpm.read(BASE), tpm.read(STATUS)), (0x81, 2));

        // Any other access does nothing.
        for at in 0..SIZE as u64 {
            for len in [1, 2, 4, 8] {
                let mut data = [0xff; 8];
                tpm.mmio(BASE + at, &mut data[..len], false);
                tpm.mmio(BASE + at, &mut data[..len], true);
                // Except for a start.
                tpm.quiesce();
            }
        }
        tpm.run(&read_pcr());
        Ok(())
    }

    #[test]
    fn invalid_commands_get_an_error() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut tpm = Tpm::start(&new(dir.path())?)?;
        // The TPM wants a startup first.
        assert_eq!(tpm.ask(&read_pcr()).0, 0x100);
        tpm.run(&startup());
        for size in [0, 1, 9, BUFFER_SIZE as u32 + 1, u32::MAX] {
            let mut command = read_pcr();
            command[2..6].copy_from_slice(&size.to_be_bytes());
            assert_eq!(tpm.ask(&command), (WRONG_SIZE, failure(WRONG_SIZE)));
        }
        let mut full = read_pcr();
        full[2..6].copy_from_slice(&(BUFFER_SIZE as u32).to_be_bytes());
        for command in [full, vec![0; 20], vec![0xff; 20], plain(0x17b, "")] {
            assert_ne!(tpm.ask(&command).0, 0);
        }
        // Every command with parameters that make no sense.
        for code in 0x11f..0x1a0 {
            for body in ["", "00", "ffffffff ffffffff ffffffff", SESSION] {
                for kind in [0x8001, 0x8002] {
                    let command = command(kind, code, body);
                    // Except for Shutdown and Clear.
                    if !matches!(code, 0x145 | 0x126) {
                        tpm.ask(&command);
                    }
                }
            }
        }
        tpm.run(&read_pcr());
        Ok(())
    }

    #[test]
    fn permanent_memory_survives_restarts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = new(dir.path())?;
        let mut tpm = Tpm::start(&path)?;
        tpm.run(&startup());
        let empty = tpm.run(&read_pcr());
        tpm.run(&extend_pcr());
        assert_ne!(tpm.run(&read_pcr()), empty);
        let key = tpm.run(&create_primary());
        tpm.run(&define_nv());
        tpm.run(&write_nv("0102030405060708"));
        // As if the power was cut: no shutdown.
        drop(tpm);

        let mut tpm = Tpm::start(&path)?;
        assert_ne!(tpm.ask(&read_nv()).0, 0);
        tpm.run(&startup());
        assert_eq!(tpm.run(&read_pcr())[HEAD + 4..], empty[HEAD + 4..]);
        assert_eq!(tpm.run(&read_nv())[16..24], [1, 2, 3, 4, 5, 6, 7, 8]);
        let public = |answer: &[u8]| answer[18..300].to_vec();
        assert_eq!(public(&tpm.run(&create_primary())), public(&key));

        // A drive that takes no more writes. The guest must not believe that
        // the value is safe.
        let other = std::fs::File::open(&path)?;
        other.lock()?;
        assert_eq!(tpm.ask(&write_nv("1111111111111111")).0, FAILURE);
        assert_eq!(tpm.ask(&read_nv()).0, FAILURE);
        drop(other);
        assert_eq!(tpm.ask(&read_nv()).0, FAILURE);
        drop(tpm);
        let mut tpm = Tpm::start(&path)?;
        tpm.run(&startup());
        assert_eq!(tpm.run(&read_nv())[16..24], [1, 2, 3, 4, 5, 6, 7, 8]);
        Ok(())
    }

    #[test]
    fn suspended_tpms_continue() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = new(dir.path())?;
        let mut tpm = Tpm::start(&path)?;
        tpm.run(&startup());
        tpm.run(&extend_pcr());
        let pcr = tpm.run(&read_pcr());
        let primary = tpm.run(&create_primary());
        let handle: String = primary[10..14].iter().map(|b| format!("{b:02x}")).collect();
        let time = |tpm: &mut Tpm| {
            let answer = tpm.run(&plain(0x181, ""));
            u64::from_be_bytes(answer[HEAD..HEAD + 8].try_into().unwrap())
        };
        std::thread::sleep(Duration::from_millis(300));
        let before = time(&mut tpm);
        assert!((300..60_000).contains(&before), "{before}");
        // The answer to the last command is still to be read.
        tpm.send(&read_pcr());
        tpm.quiesce();
        let saved = serde_json::to_vec(&tpm.save())?;
        let load = || serde_json::from_slice::<SavedTpm>(&saved);
        drop(tpm);
        std::thread::sleep(Duration::from_millis(500));

        for _ in 0..2 {
            let mut tpm = Tpm::start(&path)?;
            tpm.restore(load()?)?;
            assert_eq!(tpm.answer().1, pcr);
            let after = time(&mut tpm);
            assert!((before..before + 450).contains(&after), "{before} {after}");
            tpm.run(&plain(0x173, &handle));
            assert_eq!(tpm.run(&read_pcr()), pcr);
        }
        let copy = dir.path().join("copy.bin");
        std::fs::copy(&path, &copy)?;
        // A snapshot moves the running VM to a copy.
        let mut tpm = Tpm::start(&path)?;
        tpm.restore(load()?)?;
        tpm.move_to(&copy)?;
        tpm.run(&define_nv());
        drop(tpm);
        Tpm::start(&path)?.restore(load()?)?;
        let error = Tpm::start(&copy)?.restore(load()?).unwrap_err();
        assert!(error.to_string().contains("has changed"), "{error:#}");
        let mut damaged = load()?;
        damaged.state.truncate(100);
        assert!(Tpm::start(&path)?.restore(damaged).is_err());
        let mut damaged = load()?;
        damaged.registers.buffer.clear();
        assert!(Tpm::start(&path)?.restore(damaged).is_err());
        Ok(())
    }
}
