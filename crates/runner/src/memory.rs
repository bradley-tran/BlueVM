//! Returns memory of the guest when Windows runs low on it. The VMs take turns,
//! and each looks again before it starts, so only as many act as necessary.
use crate::Shared;
use anyhow::Result;
use bluevm_core::Library;
use bluevm_vmm::MemoryReclaim;
use std::{
    fs::File,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const INTERVAL: Duration = Duration::from_secs(5);
/// Windows should have at least this share of its RAM available.
const LOW_PERCENT: u64 = 10;
/// Dropping its cache makes a guest slower for a while, so it is not asked again
/// right away, and much later if it had little to give.
const PAUSE: Duration = Duration::from_secs(5 * 60);
const LONG_PAUSE: Duration = Duration::from_secs(30 * 60);
const WORTHWHILE: u64 = 256 << 20;
/// Windows needs a moment until it counts the memory as available.
const SETTLE: Duration = Duration::from_secs(1);

/// The RAM of this PC and how much of it is available, in bytes.
fn physical() -> Option<(u64, u64)> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: Windows fills in this structure, whose size it has checked.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
    ok.then_some((status.ullTotalPhys, status.ullAvailPhys))
}

fn is_low((total, available): (u64, u64)) -> bool {
    available < total / 100 * LOW_PERCENT
}

/// How long to leave the guest alone after this result.
fn pause(result: &MemoryReclaim) -> Duration {
    match result {
        MemoryReclaim::Done(bytes) if *bytes >= WORTHWHILE => PAUSE,
        _ => LONG_PAUSE,
    }
}

/// When the guest may be asked again.
#[derive(Default)]
struct Schedule(Option<Instant>);

impl Schedule {
    fn due(&self, now: Instant) -> bool {
        self.0.is_none_or(|next| now >= next)
    }
}

/// Runs until the VM has stopped.
pub fn watch(shared: Arc<Shared>, library: Library) -> Result<()> {
    std::thread::Builder::new()
        .name("bluevm-low-memory".into())
        .spawn(move || {
            let mut schedule = Schedule::default();
            while !shared.done.load(Ordering::Acquire) {
                std::thread::sleep(INTERVAL);
                if schedule.due(Instant::now())
                    && physical().is_some_and(is_low)
                    && shared.check_ready().is_ok()
                    // Without the turn, another VM is at it already.
                    && let Ok(Some(turn)) = library.try_memory_turn()
                    && let Some(result) = attempt(&shared, turn)
                {
                    schedule.0 = Some(Instant::now() + pause(&result));
                }
            }
        })?;
    Ok(())
}

/// Return memory while this VM has its turn.
fn attempt(shared: &Shared, turn: File) -> Option<MemoryReclaim> {
    // The VM before this one can have been enough.
    let before = physical().filter(|now| is_low(*now))?;
    tracing::info!(available = before.1, "Windows is low on memory");
    shared.reclaim_memory().ok()?;
    let result = loop {
        std::thread::sleep(Duration::from_millis(200));
        let state = shared.display.memory.lock().unwrap().clone();
        if state != MemoryReclaim::Running || shared.done.load(Ordering::Acquire) {
            break state;
        }
    };
    std::thread::sleep(SETTLE);
    drop(turn);
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_memory_is_a_share_of_all() {
        const GIB: u64 = 1 << 30;
        assert!(is_low((24 * GIB, 2 * GIB)));
        assert!(!is_low((24 * GIB, 3 * GIB)));
        assert!(is_low((8 * GIB, GIB / 2)));
        assert!(!is_low((8 * GIB, GIB)));
        let (total, available) = physical().unwrap();
        assert!(total > GIB && available > 0 && available < total);
    }

    #[test]
    fn guests_get_a_rest() {
        let now = Instant::now();
        assert!(Schedule(None).due(now));
        for (result, rest) in [
            (MemoryReclaim::Done(WORTHWHILE), PAUSE),
            (MemoryReclaim::Done(WORTHWHILE - 1), LONG_PAUSE),
            (MemoryReclaim::Failed("no driver".into()), LONG_PAUSE),
        ] {
            let schedule = Schedule(Some(now + pause(&result)));
            assert!(!schedule.due(now + rest - INTERVAL), "{result:?}");
            assert!(schedule.due(now + rest), "{result:?}");
        }
    }
}
