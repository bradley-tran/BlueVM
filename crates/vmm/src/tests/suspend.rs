//! A tiny guest that covers what a saved vCPU has to preserve, and a live guest
//! that is suspended while it writes.
use super::*;
use std::{
    path::PathBuf,
    sync::{
        RwLock,
        atomic::AtomicU32,
        mpsc::{Sender, channel},
    },
};

const BSP: u64 = 0x10000;
const AP1: u64 = 0x20000;
const AP2: u64 = 0x21000;
const VARS: u64 = 0x30000;
const READY: u64 = VARS;
const SPINS: u64 = VARS + 4;
const TIMER: u64 = VARS + 8;
const IPI: u64 = VARS + 12;
const GO: u64 = VARS + 16;
const STARTED: u64 = VARS + 20;
const SSE: u64 = VARS + 24;
const CPUS: u64 = VARS + 28;
const TSC_BEFORE: u64 = VARS + 32;
const TSC_AFTER: u64 = VARS + 40;
const TIMER_COUNT: u64 = VARS + 48;
const PATTERN: u64 = VARS + 64;

std::arch::global_asm!(
    r#"
    .section .rdata,"dr"
    .balign 16
    .globl bluevm_test_bsp
    .globl bluevm_test_ap1
    .globl bluevm_test_ap2
    .globl bluevm_test_end
    .set VARS, 0x30000

    .code32
bluevm_test_bsp:
    cli
    mov ax, 0x18
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov esp, 0x9000
    lidt [0x900]
    mov dword ptr [0xfee000f0], 0x1ff
    mov eax, cr0
    and eax, 0xfffffffb
    or eax, 2
    mov cr0, eax
    mov eax, cr4
    or eax, 0x600
    mov cr4, eax
    movups xmm7, [VARS + 64]
    cmp dword ptr [VARS + 28], 1
    je 2f
    // Wait for CPU 1, then leave an interrupt pending on it.
1:  pause
    cmp dword ptr [VARS + 4], 0
    je 1b
    mov dword ptr [0xfee00310], 0x01000000
    mov dword ptr [0xfee00300], 0x4041
2:  mov dword ptr [0xfee003e0], 0xb
    mov dword ptr [0xfee00320], 0x40
    rdtsc
    mov [VARS + 32], eax
    mov [VARS + 36], edx
    mov eax, [VARS + 48]
    mov [0xfee00380], eax
    mov dword ptr [VARS], 1
3:  cli
    cmp dword ptr [VARS + 8], 0
    jne 4f
    sti
    hlt
    jmp 3b
4:  rdtsc
    mov [VARS + 40], eax
    mov [VARS + 44], edx
    movups xmm0, [VARS + 64]
    pcmpeqd xmm0, xmm7
    pmovmskb eax, xmm0
    mov [VARS + 24], eax
    cmp dword ptr [VARS + 28], 1
    je 9f
5:  pause
    cmp dword ptr [VARS + 12], 0
    je 5b
    cmp dword ptr [VARS + 28], 2
    je 9f
    // CPU 2 has never run. Start it now.
    mov dword ptr [0xfee00310], 0x02000000
    mov dword ptr [0xfee00300], 0x4500
    mov dword ptr [0xfee00310], 0x02000000
    mov dword ptr [0xfee00300], 0x4621
6:  pause
    cmp dword ptr [VARS + 20], 0
    je 6b
9:  mov dx, 0x604
    mov ax, 0x2000
    out dx, ax
    jmp 9b

    // 0x10180: LAPIC timer
    .org bluevm_test_bsp + 0x180
    mov dword ptr [VARS + 8], 1
    mov dword ptr [0xfee000b0], 0
    iretd
    // 0x101c0: interrupt from CPU 0
    .org bluevm_test_bsp + 0x1c0
    mov dword ptr [VARS + 12], 1
    mov dword ptr [0xfee000b0], 0
    iretd

    .code16
bluevm_test_ap1:
    cli
    xor ax, ax
    mov ds, ax
    lgdt [0x520]
    lidt [0x900]
    mov eax, cr0
    or al, 1
    mov cr0, eax
    .byte 0x66, 0xea, 0x30, 0x00, 0x02, 0x00, 0x10, 0x00
    .org bluevm_test_ap1 + 0x30
    .code32
    mov ax, 0x18
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov esp, 0xa000
    mov dword ptr [0xfee000f0], 0x1ff
1:  inc dword ptr [VARS + 4]
    cmp dword ptr [VARS + 16], 0
    je 1b
    sti
2:  hlt
    jmp 2b

    .code16
bluevm_test_ap2:
    mov ax, 0x3000
    mov ds, ax
    mov byte ptr [20], 1
1:  cli
    hlt
    jmp 1b
bluevm_test_end:
    .code64
    .text
    "#
);

unsafe extern "C" {
    static bluevm_test_bsp: u8;
    static bluevm_test_ap1: u8;
    static bluevm_test_ap2: u8;
    static bluevm_test_end: u8;
}

fn code(start: *const u8, end: *const u8) -> &'static [u8] {
    // SAFETY: the symbols delimit one block of read-only data above.
    unsafe { std::slice::from_raw_parts(start, end.offset_from(start) as usize) }
}

fn word(m: &Machine, addr: u64) -> u32 {
    u32::from_le_bytes(m.ram.read(addr).unwrap())
}

fn board(m: &Machine) -> Result<Board> {
    let pci = pci::Pci::new(
        bluevm_core::Disk::raw(tempfile::tempfile()?)?,
        crate::pci::Drives::Virtio(None),
        None,
        None,
        None,
        None,
        Some(serial::Serial::new(None, Default::default())),
        m.cpus,
        Arc::new(|| {}),
    )?;
    let sink = Arc::new(ioapic::WhpInterruptSink(m.partition.clone()));
    Ok(Board::new(pci, tempfile::tempfile()?, sink))
}

/// Also drops the board's reference to the partition.
fn close(board: Board) -> Result<()> {
    board.pci.close()
}

fn run_until(m: &Machine, board: Board, suspend: bool) -> Result<(Exit, Board)> {
    let (tx, rx) = channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            if suspend {
                while word(m, READY) == 0 {
                    std::thread::sleep(Duration::from_millis(1));
                }
                // Let CPU 0 reach HLT.
                std::thread::sleep(Duration::from_millis(100));
                tx.send(Input::Suspend).unwrap();
            } else {
                // CPU 1 spins a little longer before it takes its interrupt.
                std::thread::sleep(Duration::from_millis(100));
                m.ram.put(GO, &1u32.to_le_bytes()).unwrap();
            }
        });
        cpu::run(
            m,
            board,
            &rx,
            &DisplayState::default(),
            &mut |_, _, _, _| {},
            &mut |_| {},
            &mut || {},
        )
    })
}

#[test]
#[ignore = "requires WHP and CPU virtualization"]
fn whp_save_restore() -> Result<()> {
    supervised(
        "tests::suspend::whp_save_restore",
        [1, 2, 3, 8],
        30,
        |_, cpus| {
            use whp::abi::*;
            let host = vcpu::Host::current()?;
            eprintln!("{host:?}");
            let m = Machine::new(8, cpus, Default::default())?;
            let (bsp, ap1, ap2, end) = (
                &raw const bluevm_test_bsp,
                &raw const bluevm_test_ap1,
                &raw const bluevm_test_ap2,
                &raw const bluevm_test_end,
            );
            m.ram.put(BSP, code(bsp, ap1))?;
            m.ram.put(AP1, code(ap1, ap2))?;
            m.ram.put(AP2, code(ap2, end))?;
            m.ram.put(0x520, &31u16.to_le_bytes())?;
            m.ram.put(0x522, &0x500u32.to_le_bytes())?;
            for (vector, handler) in [(0x40u64, 0x0001_0180u32), (0x41, 0x0001_01c0)] {
                let mut gate = [0u8; 8];
                gate[..2].copy_from_slice(&(handler as u16).to_le_bytes());
                gate[2] = 0x10;
                gate[5] = 0x8e;
                gate[6..].copy_from_slice(&((handler >> 16) as u16).to_le_bytes());
                m.ram.put(0x600 + vector * 8, &gate)?;
            }
            m.ram.put(0x900, &(0x42u16 * 8 - 1).to_le_bytes())?;
            m.ram.put(0x902, &0x600u32.to_le_bytes())?;
            m.ram.put(CPUS, &cpus.to_le_bytes())?;
            m.ram.put(PATTERN, b"BlueVM saved XMM")?;
            // One and a half seconds.
            let apic_hz = whp::capabilities::interrupt_clock_frequency()?;
            m.ram
                .put(TIMER_COUNT, &((apic_hz * 3 / 2) as u32).to_le_bytes())?;
            m.enter(BSP, 0)?;
            if cpus > 1 {
                m.partition.interrupt(
                    WHvX64InterruptTypeSipi,
                    WHvX64InterruptDestinationModePhysical,
                    WHvX64InterruptTriggerModeEdge,
                    1,
                    0x20,
                )?;
            }
            let (exit, old) = run_until(&m, board(&m)?, true)?;
            assert_eq!(exit, Exit::Suspended);
            m.partition.suspend_time()?;
            let saved = vcpu::save(&m.partition, cpus, None)?;
            let json = serde_json::to_string(&saved)?;
            eprintln!("{} bytes of vCPU state", json.len());
            let mut memory = vec![0; m.ram.len];
            m.ram.get(0, &mut memory)?;
            assert_eq!(word(&m, TIMER), 0, "suspended too late");
            assert_eq!(word(&m, IPI), 0);
            let spins = word(&m, SPINS);
            // Longer than the guest's timer. Frozen time must not count.
            std::thread::sleep(Duration::from_secs(3));

            let check = |m: &Machine, name: &str| -> Result<()> {
                let tsc = |addr| m.ram.read(addr).map(u64::from_le_bytes);
                let waited = (tsc(TSC_AFTER)? - tsc(TSC_BEFORE)?) as f64
                    / whp::capabilities::processor_clock_frequency()? as f64;
                eprintln!("{name}: timer after {waited:.3} s of guest time");
                assert!((1.45..2.5).contains(&waited), "{name}: {waited}");
                assert_eq!(word(m, SSE), 0xffff, "{name}: SSE state");
                if cpus > 1 {
                    assert_eq!(word(m, IPI), 1, "{name}: pending interrupt");
                    assert!(word(m, SPINS) > spins, "{name}: spinning CPU");
                }
                assert_eq!(word(m, STARTED), u32::from(cpus > 2), "{name}: late CPU");
                Ok(())
            };

            // The original continues, as after a failed save.
            m.partition.resume_time()?;
            let (exit, old) = run_until(&m, old, false)?;
            assert_eq!(exit, Exit::Off);
            close(old)?;
            check(&m, "continued")?;
            // WHP allows one partition per process.
            drop(m);

            // A new partition continues from the saved state.
            let new = Machine::new(8, cpus, Default::default())?;
            new.partition.suspend_time()?;
            new.ram.put(0, &memory)?;
            vcpu::restore(
                &new.partition,
                cpus,
                &serde_json::from_str::<Vec<_>>(&json)?,
            )?;
            let again = vcpu::save(&new.partition, cpus, None)?;
            for (a, b) in saved.iter().zip(&again) {
                for line in a.diff(b) {
                    eprintln!("restored difference: {line}");
                }
            }
            new.partition.resume_time()?;
            let (exit, board) = run_until(&new, board(&new)?, false)?;
            assert_eq!(exit, Exit::Off);
            close(board)?;
            check(&new, "restored")
        },
    )
}

/// Whether `new` still has everything that is in `old`.
fn includes(new: &serde_json::Value, old: &serde_json::Value) -> bool {
    use serde_json::Value::{Array, Object};
    match (new, old) {
        (Object(new), Object(old)) => old
            .iter()
            .all(|(key, old)| new.get(key).is_some_and(|new| includes(new, old))),
        (Array(new), Array(old)) => {
            new.len() == old.len() && new.iter().zip(old).all(|(new, old)| includes(new, old))
        }
        _ => new == old,
    }
}

/// Snapshots keep states for a long time, so later versions have to read them.
/// The file is from a Debian guest that had files open in a shared folder and
/// played a sound. It is reduced to one vCPU, and has the ISO of a live guest.
#[test]
fn states_from_v0_19_stay_readable() -> Result<()> {
    let old: serde_json::Value = serde_json::from_str(include_str!("saved-v0.19.json"))?;
    let saved: crate::suspend::Saved = serde_json::from_value(old.clone())?;
    let new = serde_json::to_value(&saved)?;
    for (part, old) in old["board"]["pci"].as_object().unwrap() {
        assert!(!old.is_null(), "{part} is not covered");
        assert!(includes(&new["board"]["pci"][part], old), "{part}");
    }
    assert!(includes(&new, &old));
    Ok(())
}

const SUSPENDS: u32 = 20;

/// Runs as root in the live guest and writes files until it is told to stop.
const WORKLOAD: &str = r#"
cd /mnt/shared/work
mkdir running || exit
trap 'touch /mnt/shared/work/finished' EXIT
exec > output 2>&1
set -ex
# With UEFI firmware, a variable has to go along with the memory and the disk.
var=/sys/firmware/efi/efivars/Round-0f8c2f0a-5d0e-4c42-9d2c-3f1f6a3b7c11
variable() {
    [ -d /sys/firmware/efi/efivars ] || return 0
    if [ -e $var ]; then
        chattr -i $var
        [ "$(cat $var | tail -c +5)" = "round $1" ]
    fi
    printf '\7\0\0\0round %s' $2 > $var
}
mkfs.ext4 -qF /dev/vda
mount /dev/vda /media
for ((i = 1; ; i++)); do
    variable $((i - 1)) $i
    n=$((i % 6))
    head -c 48M /dev/urandom > /media/$n
    (cd /media && sha256sum $n > $n.sum)
    fstrim /media
    head -c 4M /media/$n > share-$n
    cmp -n 4M /media/$n share-$n
    echo $i > round
    [ ! -e stop ] || break
done
sync
echo 3 > /proc/sys/vm/drop_caches
(cd /media && sha256sum -c *.sum)
for file in share-*; do cmp -n 4M /media/${file#share-} $file; done
umount /media
e2fsck -fn /dev/vda
echo passed
"#;

/// Type a command on a US keyboard.
fn type_line(tx: &Sender<Input>, line: &str) {
    let rows = [
        (0x10, "qwertyuiop"),
        (0x1e, "asdfghjkl"),
        (0x2c, "zxcvbnm,./"),
        (0x39, " "),
        (0x1c, "\n"),
    ];
    for c in line.chars().chain(['\n']) {
        let scan = rows
            .iter()
            .find_map(|(first, keys)| Some(first + keys.find(c)? as u8))
            .unwrap();
        press(tx, &[scan]);
    }
}

pub(super) fn press(tx: &Sender<Input>, keys: &[u8]) {
    for scan in keys.iter().copied().chain(keys.iter().map(|k| k | 0x80)) {
        let _ = tx.send(Input::Key(scan));
    }
    std::thread::sleep(Duration::from_millis(20));
}

pub(super) fn wait(what: &str, seconds: u64, mut done: impl FnMut() -> bool) -> Result<()> {
    let start = Instant::now();
    while !done() {
        ensure!(
            start.elapsed() < Duration::from_secs(seconds),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Open a console in the live guest and run `go` from the shared folder.
pub(super) fn start_script(tx: &Sender<Input>, work: &Path) -> Result<()> {
    if firmware() == Firmware::Uefi {
        // Debian's own boot menu waits until somebody makes a choice.
        for _ in 0..6 {
            std::thread::sleep(Duration::from_secs(2));
            press(tx, &[0x1c]);
        }
    }
    let mut attempt = Instant::now();
    wait("the guest did not start the workload", 150, || {
        if attempt.elapsed() > Duration::from_secs(12) {
            press(tx, &[0x1d, 0x38, 0x3c]); // Ctrl + Alt + F2
            std::thread::sleep(Duration::from_secs(3));
            type_line(tx, "sudo bash /mnt/shared/work/go");
            attempt = Instant::now();
        }
        work.join("running").exists()
    })
}

/// Start the workload and suspend the VM again and again while it runs.
fn drive(tx: &Sender<Input>, work: &Path, suspended: &AtomicU32) -> Result<()> {
    start_script(tx, work)?;
    let round = || -> u32 {
        let text = std::fs::read_to_string(work.join("round")).unwrap_or_default();
        text.trim().parse().unwrap_or(0)
    };
    for n in 0..SUSPENDS {
        let before = round();
        wait("the workload stopped", 60, || {
            round() > before || work.join("finished").exists()
        })?;
        // Interrupt each round at another point.
        std::thread::sleep(Duration::from_millis(u64::from(n * 379 % 1000)));
        tx.send(Input::Suspend)?;
        wait("the VM did not suspend", 60, || {
            suspended.load(Ordering::Acquire) > n
        })?;
    }
    std::fs::write(work.join("stop"), [])?;
    wait("the final checks did not finish", 90, || {
        work.join("finished").exists()
    })
}

const TEST_DPI: u32 = 144;

/// For tests that do not look at the picture.
pub(super) fn unseen(_: u32, _: u32, _: Option<Rect>, _: &mut Vec<u8>) {}

/// Start a VM and let `drive` control it until it powers off.
pub(super) fn drive_vm(
    lib: &bluevm_core::Library,
    id: bluevm_core::Uuid,
    drive: impl FnOnce(&Sender<Input>, &DisplayState, &AtomicU32) -> Result<()> + Send,
    present: impl FnMut(u32, u32, Option<Rect>, &mut Vec<u8>),
) -> Result<()> {
    let drive = |tx: &_, display: &_, suspended: &_, _: &Change| drive(tx, display, suspended);
    drive_and_change_vm(lib, id, drive, present)
}

/// Changes the VM while it runs, as the runner does for the manager.
pub(super) type Change<'a> = dyn Fn(Edit) -> Result<Option<String>> + 'a;

/// What `edit` needs of a running VM.
pub(super) struct Live {
    pub lease: Mutex<Lease>,
    pub network: NetworkSession,
    pub shares: ShareSession,
    pub discs: DiscSession,
}

pub(super) fn drive_and_change_vm(
    lib: &bluevm_core::Library,
    id: bluevm_core::Uuid,
    drive: impl FnOnce(&Sender<Input>, &DisplayState, &AtomicU32, &Change) -> Result<()> + Send,
    present: impl FnMut(u32, u32, Option<Rect>, &mut Vec<u8>),
) -> Result<()> {
    let drive = |tx: &_, display: &_, stops: &_, current: &RwLock<Option<Live>>| {
        drive(tx, display, stops, &|change| {
            wait("the VM did not start", 60, || {
                current.read().unwrap().is_some()
            })?;
            let live = current.read().unwrap();
            let live = live.as_ref().context("the VM has stopped")?;
            edit(
                &live.lease,
                &live.network,
                &live.shares,
                &live.discs,
                change,
            )
        })
    };
    let again = |exit| Ok(exit == Exit::Suspended);
    drive_live(lib, id, drive, present, again)
}

/// Run a VM as long as `again` says so each time it stops, with a count of
/// these stops for `drive`.
pub(super) fn drive_live(
    lib: &bluevm_core::Library,
    id: bluevm_core::Uuid,
    drive: impl FnOnce(&Sender<Input>, &DisplayState, &AtomicU32, &RwLock<Option<Live>>) -> Result<()>
    + Send,
    mut present: impl FnMut(u32, u32, Option<Rect>, &mut Vec<u8>),
    mut again: impl FnMut(Exit) -> Result<bool>,
) -> Result<()> {
    let (tx, rx) = channel();
    let stops = AtomicU32::new(0);
    // A host at 150%, which Xfce would not notice by itself.
    let display = DisplayState {
        dpi: TEST_DPI.into(),
        ..Default::default()
    };
    let current = RwLock::new(None::<Live>);
    std::thread::scope(|scope| {
        let driver = scope.spawn(|| {
            let result = drive(&tx, &display, &stops, &current);
            let _ = tx.send(Input::Force);
            result
        });
        let exit = loop {
            let lease = lib.acquire(id)?;
            let network = NetworkSession::new(lib, &lease.vm)?;
            let audio = AudioSession::new(&lease.vm, Default::default(), None);
            let shares = ShareSession::new(&lease.vm)?;
            let clipboard = ClipboardSession::new(
                &lease.vm,
                Default::default(),
                FileSession::new(lease.vm.clipboard, false),
                &GuestSession::new(false),
            );
            *current.write().unwrap() = Some(Live {
                lease: Mutex::new(lease),
                network,
                shares,
                discs: DiscSession::new(false),
            });
            let live = current.read().unwrap();
            let sessions = live.as_ref().unwrap();
            let exit = run(
                &sessions.lease,
                &sessions.network,
                &audio,
                &sessions.shares,
                &sessions.discs,
                &clipboard,
                &rx,
                &display,
                &mut present,
                |_| {},
                |_| {},
            );
            // Lets go of the VM, as a runner does when it ends.
            drop(live);
            *current.write().unwrap() = None;
            let exit = exit?;
            if !again(exit)? {
                break exit;
            }
            stops.fetch_add(1, Ordering::Release);
        };
        assert_eq!(exit, Exit::Off);
        driver.join().unwrap()
    })
}

/// Boot a Debian live guest that runs `script` while `drive` controls it, and
/// return the directory of the closed VM.
fn live_script(
    dir: &Path,
    cpus: u32,
    script: &str,
    drive: impl FnOnce(&Sender<Input>, &Path, &AtomicU32) -> Result<()> + Send,
    present: impl FnMut(u32, u32, Option<Rect>, &mut Vec<u8>),
) -> Result<PathBuf> {
    let work = tempfile::tempdir_in(dir)?;
    std::fs::write(work.path().join("go"), script)?;
    let lib = bluevm_core::Library::at(dir.join("library"))?;
    let id = live_vm(&lib, cpus, work.path())?;
    let drive = |tx: &_, _: &_, suspended: &_| drive(tx, work.path(), suspended);
    let driven = drive_vm(&lib, id, drive, present);
    let vm_dir = lib.dir(id);
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    let output = read(work.path().join("output"));
    let log = read(vm_dir.join(LOG));
    driven.with_context(|| format!("Guest output follows\n{output}\n{log}"))?;
    ensure!(
        output.lines().any(|line| line == "passed") && !kernel_problem(&log),
        "the workload failed. Guest output follows\n{output}\n{log}"
    );
    Ok(vm_dir)
}

/// A new VM that boots Debian's live system, with `work` as a shared folder.
pub(super) fn live_vm(
    lib: &bluevm_core::Library,
    cpus: u32,
    work: &Path,
) -> Result<bluevm_core::Uuid> {
    let iso = std::env::var_os("BLUEVM_TEST_ISO").context("BLUEVM_TEST_ISO")?;
    STRINGS.set(kernel_log());
    let vm = lib.create(
        "Work".into(),
        iso.into(),
        None,
        false,
        firmware(),
        security(),
        security(),
        false,
        bluevm_core::Resources {
            cpus,
            memory_mib: None,
            display: bluevm_core::DisplayMode::Gpu,
            resolution: Default::default(),
            audio: bluevm_core::AudioMode::On,
            microphone: false,
            clipboard: bluevm_core::ClipboardMode::Bidirectional,
        },
        16,
        bluevm_core::Network::default(),
        vec![bluevm_core::SharedFolder {
            name: "work".into(),
            path: work.into(),
            read_only: false,
        }],
    )?;
    Ok(vm.id)
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_workload_suspend() -> Result<()> {
    let test = "tests::suspend::live_workload_suspend";
    supervised(test, [4], 600, |dir, cpus| {
        live_script(dir, cpus, WORKLOAD, drive, unseen).map(drop)
    })
}

/// Frees space in a file system and on the bare disk.
const DISCARD: &str = r#"
cd /mnt/shared/work
mkdir running || exit
trap 'touch /mnt/shared/work/finished' EXIT
exec > output 2>&1
set -ex
[ $(cat /sys/block/vda/queue/discard_granularity) = 65536 ]
[ $(cat /sys/block/vda/queue/write_zeroes_max_bytes) = 268435456 ]
[ $(cat /sys/block/vdb/queue/discard_max_bytes) = 0 ]
mkfs.ext4 -qF /dev/vda
mount /dev/vda /media
for i in 1 2 3 4; do head -c 256M /dev/urandom > /media/$i; done
(cd /media && sha256sum 4 > sum)
sync
rm /media/[123]
sync # ext4 frees blocks when its journal commits
time fstrim -v /media
(cd /media && echo 3 > /proc/sys/vm/drop_caches && sha256sum -c sum)
umount /media
e2fsck -fn /dev/vda
head -c 256M /dev/urandom | dd of=/dev/vda bs=1M seek=8192 iflag=fullblock conv=fsync
time blkdiscard -fz -o 8G -l 256M /dev/vda
cmp -n 256M -i 0:8G /dev/zero /dev/vda
echo passed
"#;

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_discard() -> Result<()> {
    supervised("tests::suspend::live_discard", [2], 120, |dir, cpus| {
        let vm = live_script(
            dir,
            cpus,
            DISCARD,
            |tx, work, _| {
                start_script(tx, work)?;
                wait("the script", 90, || work.join("finished").exists())
            },
            unseen,
        )?;
        // Closing the disk made Windows store everything that is still needed.
        let used = bluevm_core::host_bytes(&vm)? >> 20;
        eprintln!("{used} MiB on the host after writing 1280 and keeping 256");
        ensure!((256..400).contains(&used), "the host did not get its space");
        Ok(())
    })
}

/// Free 1 GiB, and then fill the file cache with 1.5 GiB.
const MEMORY: &str = r#"
cd /mnt/shared/work
mkdir running || exit
trap 'touch /mnt/shared/work/finished' EXIT
exec > output 2>&1
set -ex
dmesg | grep 'Free page reporting enabled'
python3 - <<'END'
import os, time
data = bytearray(1 << 30)
data[::4096] = b"x" * (1 << 18)
open("full", "w").close()
while not os.path.exists("free"): time.sleep(0.1)
END
touch freed
until [ -e fill ]; do sleep 0.1; done
mkfs.ext4 -qF /dev/vda
mkdir -p /media
mount /dev/vda /media
head -c 1536M /dev/urandom > /media/data
sync
sha256sum /media/data > sum
free -m
touch cached
until [ -e check ]; do sleep 0.1; done
free -m
echo 3 > /proc/sys/vm/drop_caches
sha256sum -c sum
echo passed
"#;

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_memory() -> Result<()> {
    supervised("tests::suspend::live_memory", [4], 180, |dir, cpus| {
        let drive = |tx: &Sender<Input>, work: &Path, _: &AtomicU32| {
            let used = || crate::memory_in_use() >> 20;
            let mark = |name| std::fs::write(work.join(name), "").context("write a mark");
            let reached = |name| wait(name, 90, || work.join(name).exists());
            start_script(tx, work)?;
            reached("full")?;
            let full = used();
            mark("free")?;
            reached("freed")?;
            // Linux takes its time on purpose.
            let less = wait("the freed memory", 45, || used() + 900 < full);
            eprintln!("{full} MiB on the host with 1024 in use, {} later", used());
            less?;
            mark("fill")?;
            reached("cached")?;
            let cached = used();
            tx.send(Input::ReclaimMemory)?;
            let less = wait("the file cache", 30, || used() + 500 < cached);
            eprintln!("{cached} MiB with 1536 of files, {} after", used());
            less?;
            mark("check")?;
            wait("the script", 60, || work.join("finished").exists())
        };
        live_script(dir, cpus, MEMORY, drive, unseen).map(drop)
    })
}

/// Xfce follows the host's DPI, until the user chooses another one.
const SCALING: &str = r#"
cd /mnt/shared/work
mkdir running || exit
trap 'touch /mnt/shared/work/finished' EXIT
exec > output 2>&1
set -ex
until pid=$(pgrep -x xfsettingsd); do sleep 1; done
user=$(ps -o user= -p $pid)
run=/run/user/$(id -u $user)
as() {
    runuser -u $user -- env DISPLAY=:0 XAUTHORITY=/home/$user/.Xauthority \
        XDG_RUNTIME_DIR=$run DBUS_SESSION_BUS_ADDRESS=unix:path=$run/bus "$@"
}
dpi() { [ $(as xfconf-query -c xsettings -p /Xft/DPI) = $1 ]; }
until as xrdb -query | grep Xft.dpi; do sleep 1; done
as xrdb -query | grep -P 'Xft.dpi:\t144$'
dpi 144
as xfconf-query -c xsettings -p /Xft/DPI -s 100
sleep 6 # until xfconfd has written its file
as systemctl --user restart xfconfd
dpi 100
as xfconf-query -c xsettings -p /Xft/DPI -r
dpi 144
echo passed
"#;

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_scaling() -> Result<()> {
    supervised("tests::suspend::live_scaling", [2], 150, |dir, cpus| {
        live_script(
            dir,
            cpus,
            SCALING,
            |tx, work, _| {
                start_script(tx, work)?;
                wait("the script", 60, || work.join("finished").exists())
            },
            unseen,
        )
        .map(drop)
    })
}

/// Shows numbered frames, without a desktop.
const FRAMES: &str = r#"
cd /mnt/shared/work
mkdir running || exit
trap 'touch /mnt/shared/work/finished' EXIT
exec > output 2>&1
set -ex
python3 frames.py 20 60
echo passed
"#;

/// The number that `frames.py` has drawn at this height, in 16 cells between
/// two dark ones.
fn frame_number(width: usize, data: &[u8], y: usize) -> Option<u32> {
    let cells = (0..18).map(|cell| {
        let x = (cell * 2 + 1) * (width / 20) / 2;
        match data[(y * width + x) * 4..][..3] {
            [0x30, 0x30, 0x30] => Some(0),
            [0xe0, 0xe0, 0xe0] => Some(1),
            _ => None,
        }
    });
    let cells: Vec<u32> = cells.collect::<Option<_>>()?;
    let number = (1..17).map(|cell| cells[cell] << (cell - 1)).sum();
    (cells[0] == 0 && cells[17] == 0).then_some(number)
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_frames() -> Result<()> {
    supervised("tests::suspend::live_frames", [2], 200, |dir, cpus| {
        let mut frames: Vec<(Instant, u32)> = Vec::new();
        let present = |width: u32, height: u32, _: Option<Rect>, data: &mut Vec<u8>| {
            let (width, height) = (width as usize, height as usize);
            let numbers =
                [height / 8, height / 2, height * 7 / 8].map(|y| frame_number(width, data, y));
            if let Some(number) = numbers[1] {
                assert_eq!(numbers, [Some(number); 3], "a mix of two frames");
                frames.push((Instant::now(), number));
            }
        };
        let drive = |tx: &_, work: &Path, _: &_| {
            std::fs::write(work.join("frames.py"), include_str!("frames.py"))?;
            start_script(tx, work)?;
            wait("the script", 60, || work.join("finished").exists())
        };
        ARGS.set("systemd.unit=multi-user.target".into());
        live_script(dir, cpus, FRAMES, drive, present)?;

        assert!(frames.len() > 1100, "only {} frames", frames.len());
        let (first, last) = (frames[0], frames[frames.len() - 1]);
        let lost = (last.1 - first.1) as usize + 1 - frames.len();
        let mut intervals: Vec<Duration> = frames.windows(2).map(|w| w[1].0 - w[0].0).collect();
        intervals.sort_unstable();
        let at = |percent: usize| intervals[(intervals.len() - 1) * percent / 100];
        let rate = intervals.len() as f64 / (last.0 - first.0).as_secs_f64();
        eprintln!(
            "{} frames at {rate:.1} Hz, {lost} lost, intervals {:?} (median), {:?} (p99), {:?}",
            frames.len(),
            at(50),
            at(99),
            at(100)
        );
        assert!(frames.windows(2).all(|w| w[0].1 < w[1].1), "out of order");
        assert!(lost <= 12 && (59. ..61.).contains(&rate));
        assert!(at(99) <= Duration::from_millis(25));
        Ok(())
    })
}

/// Linux checks its timer in the first milliseconds. The check can fail if the
/// host's CPUs have other work, and then the guest panics.
#[test]
#[ignore = "requires WHP and BLUEVM_TEST_CUSTOM_ISO"]
fn live_busy_host() -> Result<()> {
    const STARTS: usize = 20;
    supervised("tests::suspend::live_busy_host", [4], 900, |dir, cpus| {
        let lib = bluevm_core::Library::at(dir.join("library"))?;
        let iso = std::env::var_os("BLUEVM_TEST_CUSTOM_ISO").context("BLUEVM_TEST_CUSTOM_ISO")?;
        let vm = lib.create(
            "Busy".into(),
            iso.into(),
            None,
            true,
            bluevm_core::Firmware::Direct,
            None,
            None,
            false,
            bluevm_core::Resources {
                cpus,
                memory_mib: None,
                display: bluevm_core::DisplayMode::Gpu,
                resolution: Default::default(),
                audio: bluevm_core::AudioMode::On,
                microphone: false,
                clipboard: bluevm_core::ClipboardMode::Bidirectional,
            },
            16,
            bluevm_core::Network::default(),
            vec![],
        )?;
        let log = lib.dir(vm.id).join(LOG);
        let read = || std::fs::read_to_string(&log).unwrap_or_default();
        let done = AtomicU32::new(0);
        let mut failed = Vec::new();
        std::thread::scope(|scope| -> Result<()> {
            for _ in 0..std::thread::available_parallelism()?.get() {
                scope.spawn(|| {
                    while done.load(Ordering::Relaxed) == 0 {
                        std::hint::spin_loop();
                    }
                });
            }
            let result = (0..STARTS).try_for_each(|_| {
                let _ = std::fs::remove_file(&log);
                drive_vm(
                    &lib,
                    vm.id,
                    |_, _, _| {
                        wait("the guest did not get far enough", 60, || {
                            let output = read();
                            output.contains("Run /init") || output.contains("Kernel panic")
                        })
                    },
                    unseen,
                )?;
                let output = read();
                let panic = output.lines().find(|line| line.contains("Kernel panic"));
                failed.extend(panic.map(str::to_owned));
                Ok(())
            });
            done.store(1, Ordering::Relaxed);
            result
        })?;
        eprintln!("{} of {STARTS} starts failed", failed.len());
        ensure!(failed.is_empty(), "{}", failed.join("\n"));
        Ok(())
    })
}
