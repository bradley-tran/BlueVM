use super::*;
use crate::{ioapic::TestSink, state::reload};
use std::sync::Mutex;

const MIB: usize = 1 << 20;
const FREE_PAGES: usize = 3;
const REPORTS: usize = 4;

/// A guest with a driver that puts its queues at the start of its RAM.
struct Guest {
    ram: Ram,
    sink: TestSink,
    device: Memory,
    /// Requests sent in each queue.
    sent: [u16; QUEUES],
    /// While this is locked, the thread finishes one more job and then waits.
    gate: Arc<Mutex<()>>,
    windows: bool,
}

fn table(queue: usize) -> u64 {
    0x10000 + 0x10000 * queue as u64
}

impl Guest {
    fn new(ram: usize, windows: bool) -> Result<Self> {
        let ram = Ram::new(ram)?;
        let gate = Arc::new(Mutex::new(()));
        let device = Self::device(&ram, windows, &gate)?;
        Ok(Self {
            ram,
            sink: TestSink::new(),
            device,
            sent: [0; QUEUES],
            gate,
            windows,
        })
    }

    fn device(ram: &Ram, windows: bool, gate: &Arc<Mutex<()>>) -> Result<Memory> {
        let gate = gate.clone();
        let wake = Arc::new(move || drop(gate.lock().unwrap()));
        Memory::new(ram, windows, wake)
    }

    fn started(ram: usize, windows: bool) -> Result<Self> {
        let mut guest = Self::new(ram, windows)?;
        guest.start(OFFERED);
        Ok(guest)
    }

    fn io(&mut self, off: usize, width: u8, write: Option<u32>) -> u32 {
        self.device.io(&self.ram, off, width, write, &self.sink)
    }

    fn start(&mut self, features: u64) {
        self.sent = [0; QUEUES];
        for (off, width, value) in [
            (20, 1, 3),
            (8, 4, 0),
            (12, 4, features as u32),
            (8, 4, 1),
            (12, 4, (features >> 32) as u32),
            (20, 1, 11),
        ] {
            self.io(off, width, Some(value));
        }
        for queue in 0..QUEUES {
            for at in [table(queue) + 0x1002, table(queue) + 0x2002] {
                self.ram.store_index(at, 0).unwrap();
            }
            for (off, width, value) in [
                (22, 2, queue as u32),
                (24, 2, 64),
                (32, 4, table(queue) as u32),
                (40, 4, table(queue) as u32 + 0x1000),
                (48, 4, table(queue) as u32 + 0x2000),
                (28, 2, 1),
            ] {
                self.io(off, width, Some(value));
            }
        }
        self.io(20, 1, Some(15));
        assert_eq!(self.io(20, 1, None), 15);
    }

    /// Send a request whose descriptors are these ranges.
    fn send(&mut self, queue: usize, ranges: &[(u64, usize)], writable: bool) {
        let base = table(queue);
        for (i, &(address, len)) in ranges.iter().enumerate() {
            let at = base + 16 * i as u64;
            let more = u16::from(i + 1 < ranges.len());
            let flags = more | if writable { 2 } else { 0 };
            self.ram.put(at, &address.to_le_bytes()).unwrap();
            self.ram.put(at + 8, &(len as u32).to_le_bytes()).unwrap();
            self.ram.put(at + 12, &flags.to_le_bytes()).unwrap();
            self.ram
                .put(at + 14, &(i as u16 + 1).to_le_bytes())
                .unwrap();
        }
        let slot = u64::from(self.sent[queue] % 64);
        self.ram.put(base + 0x1004 + 2 * slot, &[0, 0]).unwrap();
        self.sent[queue] += 1;
        self.ram
            .store_index(base + 0x1002, self.sent[queue])
            .unwrap();
        self.io(NOTIFY, 2, Some(queue as u32));
    }

    fn report(&mut self, queue: usize, ranges: &[(usize, usize)]) {
        let ranges: Vec<_> = ranges.iter().map(|&(at, len)| (at as u64, len)).collect();
        self.send(queue, &ranges, true);
    }

    fn answered(&self, queue: usize) -> u16 {
        self.ram.load_index(table(queue) + 0x2002).unwrap()
    }

    fn poll(&mut self) {
        self.device.poll(&self.ram, &self.sink);
    }

    /// Wait until the device has answered everything in this queue.
    fn wait(&mut self, queue: usize) {
        let end = Instant::now() + Duration::from_secs(20);
        while self.answered(queue) != self.sent[queue] {
            assert!(Instant::now() < end, "no answer in queue {queue}");
            self.poll();
            std::thread::yield_now();
        }
    }

    fn status(&mut self) -> u8 {
        self.io(20, 1, None) as u8
    }

    fn target(&mut self) -> usize {
        self.io(DEVICE, 4, None) as usize * PAGE
    }

    fn fill(&self, range: Range<usize>, value: u8) {
        for at in range.step_by(PAGE) {
            self.ram.put(at as u64, &[value]).unwrap();
        }
    }

    fn present(&self, range: Range<usize>) -> usize {
        let present = self.ram.pages().present(range);
        present.into_iter().filter(|p| *p).count() * PAGE
    }

    /// Programs can still get this much memory.
    fn statistics(&mut self, available: usize) {
        let mut data = vec![0, 0];
        data.extend(77u64.to_le_bytes());
        data.extend(TAG_AVAILABLE.to_le_bytes());
        data.extend((available as u64).to_le_bytes());
        self.raw_statistics(&data);
    }

    fn raw_statistics(&mut self, data: &[u8]) {
        let at = table(STATS) + 0x3000;
        self.ram.put(at, data).unwrap();
        self.send(STATS, &[(at, data.len())], false);
    }

    /// Move the pages of this range into the balloon or out of it.
    fn balloon(&mut self, queue: usize, range: Range<usize>) {
        let pages: Vec<_> = range.step_by(PAGE).map(|at| (at / PAGE) as u32).collect();
        for pages in pages.chunks(256) {
            let list: Vec<u8> = match self.windows {
                true => pages
                    .iter()
                    .flat_map(|&p| u64::from(p).to_le_bytes())
                    .collect(),
                false => pages.iter().flat_map(|p| p.to_le_bytes()).collect(),
            };
            let at = table(queue) + 0x3000;
            self.ram.put(at, &list).unwrap();
            self.send(queue, &[(at, list.len())], false);
            let now = self.io(DEVICE + 4, 4, None);
            let now = match queue {
                INFLATE => now + pages.len() as u32,
                _ => now - pages.len() as u32,
            };
            self.io(DEVICE + 4, 4, Some(now));
        }
    }

    /// Let the device work until this is true.
    fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !done(self) {
            assert!(Instant::now() < end, "{what}");
            self.poll();
            if self.device.step(&self.ram, &self.sink) {
                self.device.trim();
            }
            std::thread::yield_now();
        }
    }

    fn result(&mut self) -> MemoryReclaim {
        let mut report = None;
        self.until("no result", |guest| {
            report = guest.device.take_report();
            report.is_some()
        });
        report.unwrap()
    }

    /// Continue in a new process.
    fn restore(&mut self) -> Result<()> {
        assert!(self.device.idle());
        let saved = reload(self.device.save());
        self.device = Self::device(&self.ram, self.windows, &self.gate)?;
        self.device.restore(saved, &self.ram)
    }
}

fn failed(reason: &str) -> MemoryReclaim {
    MemoryReclaim::Failed(reason.into())
}

#[test]
fn drivers_find_what_they_need() -> Result<()> {
    let mut guest = Guest::new(8 * MIB, false)?;
    assert_eq!(extract(&guest.device.pci.config, 0, 4), 0x1045_1af4);
    assert_eq!(guest.io(4, 4, None), 0x1000_0027);
    guest.io(0, 4, Some(1));
    assert_eq!(guest.io(4, 4, None), 1);
    guest.start(OFFERED);
    // Linux only reports if 32 blocks fit into a queue.
    for queue in 0..QUEUES as u32 {
        guest.io(22, 2, Some(queue));
        assert_eq!((guest.io(24, 2, None), guest.io(30, 2, None)), (64, 0));
    }
    assert_eq!(guest.io(18, 2, None), 5);
    assert_eq!(guest.target(), 0);
    guest.io(DEVICE + 4, 4, Some(12));
    assert_eq!(guest.io(DEVICE + 4, 4, None), 12);
    // It cannot set its own goal.
    guest.io(DEVICE, 4, Some(12));
    assert_eq!(guest.target(), 0);
    Ok(())
}

#[test]
fn reported_blocks_go_before_the_answer() -> Result<()> {
    let mut guest = Guest::started(96 * MIB, false)?;
    // Old and new versions of Linux number the queue differently.
    for (round, queue) in [REPORTS, FREE_PAGES, REPORTS].into_iter().enumerate() {
        guest.fill(8 * MIB..96 * MIB, 1);
        let blocks = [
            (60 * MIB, 8 * MIB),
            (16 * MIB, 4 * MIB),
            (20 * MIB, 2 * MIB),
        ];
        guest.report(queue, &blocks);
        while guest.answered(queue) != guest.sent[queue] {
            guest.poll();
        }
        for (at, len) in blocks {
            assert_eq!(guest.present(at..at + len), 0, "round {round}");
        }
        assert_eq!(guest.present(8 * MIB..96 * MIB), 74 * MIB);
        // The guest can use a block again after the answer.
        guest.fill(17 * MIB..18 * MIB, 9);
        assert_eq!(guest.ram.read::<1>(17 * MIB as u64)?, [9]);
    }
    assert!(guest.device.intx_asserted());
    Ok(())
}

#[test]
fn the_answer_waits_for_the_thread() -> Result<()> {
    let mut guest = Guest::started(32 * MIB, false)?;
    guest.fill(8 * MIB..16 * MIB, 1);
    let gate = guest.gate.clone();
    let closed = gate.lock().unwrap();
    guest.report(REPORTS, &[(8 * MIB, MIB)]);
    guest.wait(REPORTS);
    // The thread now waits at the gate and does not see this.
    guest.report(REPORTS, &[(9 * MIB, MIB)]);
    std::thread::sleep(Duration::from_millis(20));
    guest.poll();
    assert_eq!((guest.answered(REPORTS), guest.device.idle()), (1, false));
    assert_eq!(guest.present(9 * MIB..10 * MIB), MIB);
    drop(closed);
    guest.wait(REPORTS);
    assert_eq!(guest.present(9 * MIB..10 * MIB), 0);
    assert!(guest.device.idle());
    Ok(())
}

#[test]
fn indirect_reports_work() -> Result<()> {
    let mut guest = Guest::started(32 * MIB, false)?;
    guest.fill(8 * MIB..16 * MIB, 1);
    for (i, address) in [8 * MIB, 12 * MIB].into_iter().enumerate() {
        let at = 0x80000 + 16 * i as u64;
        guest.ram.put(at, &(address as u64).to_le_bytes())?;
        guest.ram.put(at + 8, &(2 * MIB as u32).to_le_bytes())?;
        guest
            .ram
            .put(at + 12, &(2 | (1 - i as u16)).to_le_bytes())?;
        guest.ram.put(at + 14, &1u16.to_le_bytes())?;
    }
    let at = table(REPORTS);
    guest.ram.put(at, &0x80000u64.to_le_bytes())?;
    guest.ram.put(at + 8, &32u32.to_le_bytes())?;
    guest.ram.put(at + 12, &4u16.to_le_bytes())?;
    guest.ram.store_index(at + 0x1002, 1)?;
    guest.sent[REPORTS] = 1;
    guest.io(NOTIFY, 2, Some(REPORTS as u32));
    guest.wait(REPORTS);
    assert_eq!(guest.present(8 * MIB..16 * MIB), 4 * MIB);
    Ok(())
}

#[test]
fn only_whole_pages_inside_ram_go() -> Result<()> {
    let mut guest = Guest::started(32 * MIB, false)?;
    guest.fill(8 * MIB..32 * MIB, 1);
    // Overlapping, and with parts of pages at both ends.
    guest.report(
        REPORTS,
        &[
            (8 * MIB + 1, 2 * PAGE),
            (9 * MIB, MIB),
            (9 * MIB + PAGE, 2 * MIB),
            (12 * MIB + 5, 10),
        ],
    );
    guest.wait(REPORTS);
    assert_eq!(guest.present(8 * MIB..9 * MIB), MIB - PAGE);
    assert_eq!(guest.present(9 * MIB..11 * MIB + PAGE), 0);
    assert_eq!(guest.present(11 * MIB + PAGE..32 * MIB), 21 * MIB - PAGE);
    for bad in [
        [(8 * MIB, MIB), (31 * MIB, 2 * MIB)],
        [(8 * MIB, MIB), (usize::MAX - MIB, MIB)],
        [(8 * MIB, MIB), (0xc000_0000, MIB)],
    ] {
        guest.fill(8 * MIB..9 * MIB, 1);
        guest.report(REPORTS, &bad);
        assert_ne!(guest.status() & NEEDS_RESET, 0);
        assert_eq!(guest.present(8 * MIB..9 * MIB), MIB);
        // It works again after a reset.
        guest.io(20, 1, Some(0));
        guest.start(OFFERED);
        guest.report(REPORTS, &[(8 * MIB, MIB)]);
        guest.wait(REPORTS);
        assert_eq!(guest.present(8 * MIB..9 * MIB), 0);
    }
    // Blocks are buffers for the device.
    guest.send(REPORTS, &[(8 * MIB as u64, MIB)], false);
    assert_ne!(guest.status() & NEEDS_RESET, 0);
    Ok(())
}

#[test]
fn the_hole_below_4_gib_is_no_memory() -> Result<()> {
    const GIB: usize = 1 << 30;
    let mut guest = Guest::started(3 * GIB + 64 * MIB, false)?;
    let edge = 3 * GIB - 4 * MIB;
    guest.fill(edge..edge + 4 * MIB, 1);
    // The same memory follows it in the host, but not in the guest.
    guest.fill(4 * GIB..4 * GIB + 4 * MIB, 1);
    guest.report(REPORTS, &[(edge, 4 * MIB), (4 * GIB, 2 * MIB)]);
    guest.wait(REPORTS);
    assert_eq!(guest.present(edge..edge + 8 * MIB), 2 * MIB);
    guest.report(REPORTS, &[(edge, 8 * MIB)]);
    assert_ne!(guest.status() & NEEDS_RESET, 0);
    Ok(())
}

#[test]
fn a_reset_ends_when_the_thread_is_done() -> Result<()> {
    let mut guest = Guest::started(32 * MIB, false)?;
    let gate = guest.gate.clone();
    let closed = gate.lock().unwrap();
    guest.report(REPORTS, &[(8 * MIB, MIB)]);
    guest.wait(REPORTS);
    guest.fill(9 * MIB..10 * MIB, 1);
    guest.report(REPORTS, &[(9 * MIB, MIB)]);
    guest.io(20, 1, Some(0));
    for _ in 0..10 {
        guest.poll();
        assert_ne!(guest.status(), 0);
    }
    drop(closed);
    while guest.status() != 0 {
        guest.poll();
    }
    assert_eq!(guest.present(9 * MIB..10 * MIB), 0);
    // The next driver does not get the answer to the old report.
    guest.start(OFFERED);
    guest.poll();
    assert_eq!(guest.answered(REPORTS), 0);
    Ok(())
}

#[test]
fn a_stopping_vm_waits_for_the_thread() -> Result<()> {
    let mut guest = Guest::started(32 * MIB, false)?;
    guest.fill(8 * MIB..24 * MIB, 1);
    for at in 8..24 {
        guest.report(REPORTS, &[(at * MIB, MIB)]);
    }
    let Guest { ram, device, .. } = guest;
    drop(device);
    // Nobody returns memory of the next VM or of a saved one.
    assert_eq!(Arc::strong_count(ram.pages()), 1);
    Ok(())
}

#[test]
fn reports_continue_after_a_restore() -> Result<()> {
    let mut guest = Guest::started(32 * MIB, false)?;
    for round in 0..3 {
        guest.fill(8 * MIB..12 * MIB, 1);
        guest.report(REPORTS, &[(8 * MIB, 4 * MIB)]);
        guest.wait(REPORTS);
        assert_eq!(guest.present(8 * MIB..12 * MIB), 0, "round {round}");
        guest.restore()?;
        assert!(guest.device.intx_asserted());
        // There is nothing in the balloon that the guest would get back.
        assert!(!guest.device.state.announce);
    }
    Ok(())
}

const RAM: usize = 768 * MIB;

#[test]
fn the_cache_goes() -> Result<()> {
    let mut guest = Guest::started(RAM, false)?;
    guest.statistics(700 * MIB);
    let cache = 256 * MIB..RAM - 60 * MIB;
    guest.fill(cache.clone(), 1);
    guest.device.reclaim();
    guest.until("no question", |g| g.answered(STATS) == 1);
    assert_eq!(guest.target(), 0);
    // The guest keeps 512 MiB.
    guest.statistics(600 * MIB);
    guest.until("no goal", |g| g.target() != 0);
    assert_eq!(guest.target(), 88 * MIB);
    let taken = cache.start..cache.start + 88 * MIB;
    guest.balloon(INFLATE, taken.clone());
    // It gets everything back as soon as it is gone.
    guest.until("the balloon stays", |g| g.target() == 0);
    assert_eq!(guest.present(cache), 452 * MIB - 88 * MIB);
    assert_eq!(guest.answered(INFLATE), guest.sent[INFLATE]);
    guest.balloon(DEFLATE, taken.clone());
    guest.fill(taken.clone(), 2);
    assert!(matches!(guest.result(), MemoryReclaim::Done(_)));
    assert_eq!(guest.answered(DEFLATE), guest.sent[DEFLATE]);
    // What the guest writes afterwards stays.
    assert_eq!(guest.present(taken.clone()), 88 * MIB);
    assert_eq!(guest.ram.read::<1>(taken.start as u64)?, [2]);
    // The balloon only counts pages while it has a goal.
    assert!(guest.device.state.squeeze.is_none());
    Ok(())
}

#[test]
fn pages_leave_the_balloon_after_the_thread_is_done() -> Result<()> {
    let mut guest = Guest::started(RAM, false)?;
    guest.statistics(RAM);
    guest.device.reclaim();
    guest.until("no question", |g| g.answered(STATS) == 1);
    guest.statistics(RAM - 56 * MIB);
    guest.until("no goal", |g| g.target() != 0);
    guest.fill(300 * MIB..400 * MIB, 1);
    let gate = guest.gate.clone();
    let closed = gate.lock().unwrap();
    guest.report(REPORTS, &[(600 * MIB, MIB)]);
    guest.wait(REPORTS);
    // Too much for one batch, so the first part is on its way.
    guest.balloon(INFLATE, 300 * MIB..370 * MIB);
    guest.until("no batch", |g| !g.device.idle());
    guest.balloon(INFLATE, 370 * MIB..372 * MIB);
    // A program needs memory at once.
    guest.balloon(DEFLATE, 300 * MIB..301 * MIB);
    guest.balloon(DEFLATE, 370 * MIB..372 * MIB);
    guest.poll();
    assert_eq!(guest.answered(DEFLATE), 0);
    drop(closed);
    guest.wait(DEFLATE);
    guest.fill(300 * MIB..301 * MIB, 5);
    guest.result();
    assert_eq!(guest.present(300 * MIB..301 * MIB), MIB);
    assert_eq!(guest.present(301 * MIB..370 * MIB), 0);
    // These left the balloon before their turn.
    assert_eq!(guest.present(370 * MIB..400 * MIB), 30 * MIB);
    Ok(())
}

#[test]
fn a_guest_that_does_not_cooperate_loses_nothing() -> Result<()> {
    let mut guest = Guest::new(RAM, false)?;
    guest.device.reclaim();
    assert_eq!(guest.result(), failed(NO_DRIVER));
    guest.start(OFFERED);
    // It never sends statistics.
    guest.device.reclaim();
    assert_eq!(guest.result(), failed(NO_STATISTICS));
    // The service that knows them does not run.
    guest.raw_statistics(&[0xff; 40]);
    guest.device.reclaim();
    guest.until("no question", |g| g.answered(STATS) == 1);
    guest.raw_statistics(&[6, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
    assert_eq!(guest.result(), failed(NO_STATISTICS));
    // It has nothing to spare.
    guest.device.reclaim();
    guest.until("no question", |g| g.answered(STATS) == 2);
    guest.statistics(520 * MIB);
    assert!(matches!(guest.result(), MemoryReclaim::Done(_)));
    assert_eq!(guest.target(), 0);
    // It ignores the goal.
    guest.device.reclaim();
    guest.until("no question", |g| g.answered(STATS) == 3);
    guest.statistics(700 * MIB);
    guest.until("no goal", |g| g.target() != 0);
    assert!(matches!(guest.result(), MemoryReclaim::Done(_)));
    assert_eq!(guest.target(), 0);
    Ok(())
}

#[test]
fn the_balloon_stops_if_the_guest_needs_memory() -> Result<()> {
    let mut guest = Guest::started(RAM, false)?;
    guest.statistics(RAM);
    guest.device.reclaim();
    guest.until("no question", |g| g.answered(STATS) == 1);
    guest.statistics(RAM);
    guest.until("no goal", |g| g.target() != 0);
    let mut at = 300 * MIB;
    guest.until("no second question", |g| {
        // Slowly, but without a stop.
        std::thread::sleep(Duration::from_millis(5));
        g.balloon(INFLATE, at..at + 16 * PAGE);
        at += 16 * PAGE;
        g.answered(STATS) == 2
    });
    assert_ne!(guest.target(), 0);
    guest.statistics(200 * MIB);
    guest.until("the balloon stays", |g| g.target() == 0);
    Ok(())
}

#[test]
fn a_restart_ends_the_request() -> Result<()> {
    let mut guest = Guest::started(RAM, false)?;
    guest.statistics(RAM);
    guest.device.reclaim();
    guest.until("no question", |g| g.answered(STATS) == 1);
    guest.statistics(RAM);
    guest.until("no goal", |g| g.target() != 0);
    guest.balloon(INFLATE, 300 * MIB..310 * MIB);
    guest.io(20, 1, Some(0));
    assert_eq!(guest.device.take_report(), Some(failed(RESTARTED)));
    guest.start(OFFERED);
    assert_eq!(guest.target(), 0);
    Ok(())
}

#[test]
fn a_restored_guest_gets_its_memory_back() -> Result<()> {
    let mut guest = Guest::started(RAM, false)?;
    guest.statistics(RAM);
    guest.device.reclaim();
    guest.until("no question", |g| g.answered(STATS) == 1);
    guest.statistics(RAM);
    guest.until("no goal", |g| g.target() != 0);
    guest.balloon(INFLATE, 300 * MIB..310 * MIB);
    guest.io(ISR, 1, None);
    guest.restore()?;
    assert_eq!((guest.target(), guest.io(DEVICE + 4, 4, None)), (0, 2560));
    guest.device.step(&guest.ram, &guest.sink);
    assert_eq!(guest.io(ISR, 1, None) & 2, 2);
    guest.balloon(DEFLATE, 300 * MIB..310 * MIB);
    assert_eq!(guest.answered(DEFLATE), guest.sent[DEFLATE]);
    // The statistics are still in the device, so it can ask again.
    guest.device.reclaim();
    guest.until("no question", |g| g.answered(STATS) == 2);
    Ok(())
}

#[test]
fn windows_guests_give_back_zeros() -> Result<()> {
    let mut guest = Guest::started(RAM, true)?;
    guest.statistics(RAM);
    guest.fill(200 * MIB..400 * MIB, 1);
    guest.fill(400 * MIB..500 * MIB, 0);
    guest.device.reclaim();
    guest.until("no question", |g| g.answered(STATS) == 1);
    guest.statistics(612 * MIB);
    guest.until("no goal", |g| g.target() != 0);
    guest.balloon(INFLATE, 300 * MIB..400 * MIB);
    guest.until("the balloon stays", |g| g.target() == 0);
    // It would clear them later, which gives them memory again.
    assert_eq!(guest.present(200 * MIB..500 * MIB), 300 * MIB);
    guest.balloon(DEFLATE, 300 * MIB..400 * MIB);
    guest.fill(300 * MIB..400 * MIB, 0);
    guest.until("no search", |g| {
        let phase = &g.device.state.squeeze.as_ref().unwrap().phase;
        matches!(phase, Phase::Trim { .. })
    });
    // Windows starts to use one of these pages before the guest stops.
    guest.fill(350 * MIB..350 * MIB + PAGE, 7);
    assert!(matches!(guest.result(), MemoryReclaim::Done(_)));
    assert_eq!(guest.present(200 * MIB..300 * MIB), 100 * MIB);
    assert_eq!(guest.present(300 * MIB..500 * MIB), PAGE);
    assert_eq!(guest.ram.read::<1>(350 * MIB as u64)?, [7]);
    Ok(())
}

#[test]
fn windows_guests_without_the_driver_give_back_zeros_too() -> Result<()> {
    let mut guest = Guest::new(32 * MIB, true)?;
    guest.fill(8 * MIB..16 * MIB, 0);
    guest.fill(16 * MIB..24 * MIB, 1);
    guest.device.reclaim();
    assert!(matches!(guest.result(), MemoryReclaim::Done(_)));
    assert_eq!(guest.present(8 * MIB..24 * MIB), 8 * MIB);
    Ok(())
}
