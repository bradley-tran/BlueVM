//! The memory of the host behind a guest. Windows reserves all of it when the
//! VM starts, but provides real memory for a page only when it is first used.
//! This module gives back what is not needed at the moment. The reservation
//! stays, so the guest can use the page again at any time.
use anyhow::{Context, Result, ensure};
use std::{
    io::Error,
    ops::Range,
    ptr::{NonNull, null, null_mut},
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::Instant,
};
use windows_sys::Win32::System::{
    Memory::{
        DiscardVirtualMemory, MEM_COMMIT, MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE,
        MEM_REPLACE_PLACEHOLDER, MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS,
        PAGE_READWRITE, VirtualAlloc2, VirtualFree,
    },
    ProcessStatus::{
        K32GetProcessMemoryInfo, K32QueryWorkingSetEx, PROCESS_MEMORY_COUNTERS_EX,
        PROCESS_MEMORY_COUNTERS_EX2, PSAPI_WORKING_SET_EX_INFORMATION,
    },
    Threading::GetCurrentProcess,
};

pub const PAGE: usize = 4096;
/// Guest RAM consists of allocations of this size, because the time to discard
/// even a few pages grows with the size of their allocation.
pub const PIECE: usize = 64 << 20;
/// Each call takes about 0.15 ms, so shorter runs of pages are not worth it.
pub const MIN_RUN: usize = 64 << 10;
/// More threads than this do not return memory any faster.
const THREADS: usize = 4;

/// Contiguous memory that is zero at first. Guest RAM comes first, followed by
/// everything else that the guest can see.
pub struct Pages {
    base: NonNull<u8>,
    ram: usize,
    len: usize,
    /// Where each allocation starts that has to be freed.
    parts: Vec<usize>,
}

// SAFETY: the allocations live as long as this. It only hands out their address,
// and all its own accesses are atomic.
unsafe impl Send for Pages {}
unsafe impl Sync for Pages {}

impl Pages {
    pub fn new(ram: usize, rest: usize) -> Result<Self> {
        let len = ram + rest;
        ensure!(
            ram.is_multiple_of(PAGE) && rest.is_multiple_of(PAGE) && rest > 0,
            "memory must be page aligned"
        );
        // SAFETY: this only reserves addresses that nothing else uses.
        let base = unsafe {
            VirtualAlloc2(
                null_mut(),
                null(),
                len,
                MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
                PAGE_NOACCESS,
                null_mut(),
                0,
            )
        };
        let mut pages = Self {
            base: NonNull::new(base.cast()).context("insufficient addresses for the VM")?,
            ram,
            len,
            parts: vec![0],
        };
        let mut start = 0;
        while start < len {
            let end = if start < ram {
                (start + PIECE).min(ram)
            } else {
                len
            };
            let (at, size) = (pages.at(start).cast(), end - start);
            // SAFETY: the reservation from `start` to `len` is still unused and
            // belongs to this value. It is split before its first part becomes
            // real memory.
            unsafe {
                if end < len {
                    ensure!(
                        VirtualFree(at, size, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER) != 0,
                        "divide the memory for the VM: {}",
                        Error::last_os_error()
                    );
                    pages.parts.push(end);
                }
                let got = VirtualAlloc2(
                    null_mut(),
                    at,
                    size,
                    MEM_RESERVE | MEM_COMMIT | MEM_REPLACE_PLACEHOLDER,
                    PAGE_READWRITE,
                    null_mut(),
                    0,
                );
                if got.is_null() {
                    return Err(Error::last_os_error()).context("insufficient memory for VM");
                }
            }
            start = end;
        }
        Ok(pages)
    }

    pub fn ram(&self) -> usize {
        self.ram
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// The address of a byte, or of the end.
    pub fn at(&self, offset: usize) -> *mut u8 {
        assert!(offset <= self.len);
        // SAFETY: this is inside the reservation or just behind it.
        unsafe { self.base.as_ptr().add(offset) }
    }

    /// The parts of this range that each belong to a single allocation.
    pub fn split(&self, range: Range<usize>) -> impl Iterator<Item = Range<usize>> + use<> {
        let (mut start, ram) = (range.start, self.ram);
        std::iter::from_fn(move || {
            let border = match start < ram {
                true => (start + 1).next_multiple_of(PIECE).min(ram),
                false => range.end,
            };
            let part = start..border.min(range.end);
            start = part.end;
            (!part.is_empty()).then_some(part)
        })
    }

    /// Give a range of guest RAM back to Windows. Whoever uses it next finds
    /// what was there before or zeros, so nobody may need its contents.
    pub fn discard(&self, range: Range<usize>) -> Result<()> {
        ensure!(
            range.start.is_multiple_of(PAGE)
                && range.end.is_multiple_of(PAGE)
                && range.end <= self.ram,
            "invalid range of memory {range:#x?}"
        );
        for part in self.split(range) {
            // SAFETY: the range is inside one allocation of guest RAM. Its pages
            // stay valid, and no ordinary references into it exist.
            let error = unsafe { DiscardVirtualMemory(self.at(part.start).cast(), part.len()) };
            ensure!(
                error == 0,
                "return memory to Windows: {}",
                Error::from_raw_os_error(error as i32)
            );
        }
        Ok(())
    }

    fn is_zero(&self, page: usize) -> bool {
        assert!(page < self.len / PAGE);
        // SAFETY: the page is initialized, aligned and stays mapped for this
        // borrow. The guest can write to it at any time, hence the atomics.
        let words = unsafe {
            std::slice::from_raw_parts(self.at(page * PAGE).cast::<AtomicU64>(), PAGE / 8)
        };
        words.as_chunks::<8>().0.iter().all(|line| {
            line.iter()
                .fold(0, |all, word| all | word.load(Ordering::Relaxed))
                == 0
        })
    }

    /// Runs of pages in this range that take memory on Windows although they
    /// only contain zeros. Pages without memory stay as they are, while merely
    /// reading them would give them some.
    pub fn find_zeros(&self, range: Range<usize>) -> Vec<Range<usize>> {
        let first = range.start / PAGE;
        let present = self.present(range);
        let pages = present.iter().enumerate().filter(|(_, present)| **present);
        let zeros = pages
            .map(|(i, _)| first + i)
            .filter(|&page| self.is_zero(page));
        let mut runs = join(zeros.map(|page| page * PAGE..(page + 1) * PAGE));
        runs.retain(|run| run.len() >= MIN_RUN);
        runs
    }

    /// Which pages of this range have memory.
    pub fn present(&self, range: Range<usize>) -> Vec<bool> {
        let entry = |at| PSAPI_WORKING_SET_EX_INFORMATION {
            VirtualAddress: self.at(at).cast(),
            ..Default::default()
        };
        let mut entries: Vec<_> = range.step_by(PAGE).map(entry).collect();
        let size = size_of_val(&entries[..]) as u32;
        // SAFETY: Windows fills in the second half of each entry.
        let ok =
            unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), entries.as_mut_ptr().cast(), size) };
        entries
            .iter()
            // SAFETY: the union consists of plain numbers.
            .map(|entry| ok != 0 && unsafe { entry.VirtualAttributes.Flags } & 1 != 0)
            .collect()
    }

    /// Return those of these runs that still contain only zeros, until the time
    /// is up. Nobody else may write to guest RAM meanwhile. Returns the number
    /// of bytes, and removes the runs that it has looked at.
    pub fn discard_zeros(&self, runs: &mut Vec<Range<usize>>, end: Instant) -> usize {
        let bytes = AtomicUsize::new(0);
        let next = AtomicUsize::new(0);
        let work = || {
            while Instant::now() < end
                && let Some(run) = runs.get(next.fetch_add(1, Ordering::Relaxed))
            {
                let pages = run.start / PAGE..run.end / PAGE;
                let zeros = pages.filter(|&page| self.is_zero(page));
                for run in join(zeros.map(|page| page * PAGE..(page + 1) * PAGE)) {
                    if run.len() >= MIN_RUN && self.discard(run.clone()).is_ok() {
                        bytes.fetch_add(run.len(), Ordering::Relaxed);
                    }
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..THREADS {
                scope.spawn(work);
            }
            work();
        });
        runs.drain(..next.into_inner().min(runs.len()));
        bytes.into_inner()
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        for &start in &self.parts {
            // SAFETY: each is an allocation or reservation of this value, and
            // the partition that used it is gone.
            unsafe {
                VirtualFree(self.at(start).cast(), 0, MEM_RELEASE);
            }
        }
    }
}

/// Join ranges that follow each other directly.
pub fn join(ranges: impl IntoIterator<Item = Range<usize>>) -> Vec<Range<usize>> {
    let mut joined: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match joined.last_mut() {
            Some(last) if last.end == range.start => last.end = range.end,
            _ => joined.push(range),
        }
    }
    joined
}

/// Memory that only this process uses, in bytes. Nearly all of it belongs to
/// the guest.
pub fn in_use() -> u64 {
    // The larger structure needs Windows 10 22H2 with updates.
    let mut new = PROCESS_MEMORY_COUNTERS_EX2::default();
    let mut old = PROCESS_MEMORY_COUNTERS_EX::default();
    // SAFETY: both are plain numbers, and Windows gets their real sizes.
    unsafe {
        let process = GetCurrentProcess();
        let size = size_of_val(&new) as u32;
        if K32GetProcessMemoryInfo(process, (&raw mut new).cast(), size) != 0 {
            return new.PrivateWorkingSetSize as u64;
        }
        K32GetProcessMemoryInfo(process, (&raw mut old).cast(), size_of_val(&old) as u32);
    }
    old.WorkingSetSize as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const MIB: usize = 1 << 20;

    fn fill(pages: &Pages, range: Range<usize>, value: u64) {
        for at in range.step_by(PAGE) {
            // SAFETY: tests stay inside the allocation and access it atomically.
            let word = unsafe { &*pages.at(at).cast::<AtomicU64>() };
            word.store(value, Ordering::Relaxed);
        }
    }

    fn count(pages: &Pages, range: Range<usize>) -> usize {
        pages.present(range).into_iter().filter(|p| *p).count() * PAGE
    }

    #[test]
    fn memory_goes_back_across_allocations() -> Result<()> {
        // The last piece is smaller than the others.
        let pages = Pages::new(2 * PIECE + 24 * MIB, MIB)?;
        assert_eq!(pages.parts, [0, PIECE, 2 * PIECE, 2 * PIECE + 24 * MIB]);
        assert_eq!(count(&pages, 0..pages.len()), 0);
        fill(&pages, 0..pages.len(), 7);
        assert_eq!(count(&pages, 0..pages.len()), pages.len());
        let gone = PIECE - MIB..2 * PIECE + MIB;
        assert_eq!(pages.split(gone.clone()).count(), 3);
        pages.discard(gone.clone())?;
        assert_eq!(count(&pages, gone.clone()), 0);
        assert_eq!(count(&pages, 0..pages.len()), pages.len() - gone.len());
        // The neighbors keep their contents, and the pages can be used again.
        assert!(!pages.is_zero(gone.start / PAGE - 1) && !pages.is_zero(gone.end / PAGE));
        assert!(
            gone.clone()
                .step_by(PAGE)
                .all(|at| pages.is_zero(at / PAGE))
        );
        fill(&pages, gone.clone(), 9);
        assert_eq!(count(&pages, gone), PIECE + 2 * MIB);
        Ok(())
    }

    #[test]
    fn only_guest_ram_can_go() -> Result<()> {
        let pages = Pages::new(8 * MIB, MIB)?;
        fill(&pages, 0..9 * MIB, 1);
        for bad in [8 * MIB - PAGE..8 * MIB + PAGE, 1..PAGE, 0..PAGE + 1] {
            assert!(pages.discard(bad).is_err());
        }
        assert_eq!(count(&pages, 0..9 * MIB), 9 * MIB);
        pages.discard(PAGE..PAGE)?;
        assert!(Pages::new(8 * MIB + 1, MIB).is_err());
        Ok(())
    }

    #[test]
    fn finds_zeros_without_using_memory() -> Result<()> {
        let pages = Pages::new(PIECE, MIB)?;
        assert!(pages.find_zeros(0..PIECE).is_empty());
        assert_eq!(count(&pages, 0..PIECE), 0);
        fill(&pages, 0..8 * MIB, 0);
        // One page with data divides the zeros. A short run does not count.
        fill(&pages, 4 * MIB..4 * MIB + PAGE, 3);
        fill(&pages, 8 * MIB - MIN_RUN..8 * MIB - MIN_RUN + PAGE, 3);
        let mut runs = pages.find_zeros(0..PIECE);
        assert_eq!(
            runs,
            [0..4 * MIB, 4 * MIB + PAGE..8 * MIB - MIN_RUN],
            "{runs:?}"
        );
        // The guest uses one of the pages before they go.
        fill(&pages, 6 * MIB..6 * MIB + PAGE, 5);
        let end = Instant::now() + Duration::from_secs(60);
        let bytes = pages.discard_zeros(&mut runs, end);
        assert_eq!(bytes, 8 * MIB - MIN_RUN - 2 * PAGE);
        assert!(runs.is_empty() && !pages.is_zero(6 * MIB / PAGE));
        assert_eq!(count(&pages, 0..PIECE), 8 * MIB - bytes);
        Ok(())
    }

    #[test]
    fn a_pause_ends_in_time() -> Result<()> {
        let pages = Pages::new(8 * MIB, MIB)?;
        fill(&pages, 0..8 * MIB, 0);
        let mut runs = pages.find_zeros(0..8 * MIB);
        assert_eq!(pages.discard_zeros(&mut runs, Instant::now()), 0);
        assert_eq!(runs, vec![0..8 * MIB]);
        Ok(())
    }

    #[test]
    fn use_of_memory_follows_the_guest() -> Result<()> {
        let pages = Pages::new(512 * MIB, MIB)?;
        let mut seen = Vec::new();
        // Other tests of this process use and free memory at the same time.
        for _ in 0..10 {
            let before = in_use();
            fill(&pages, 0..512 * MIB, 1);
            let full = in_use();
            pages.discard(0..512 * MIB)?;
            let after = in_use();
            let near = |more: u64, less: u64| {
                more.saturating_sub(less)
                    .abs_diff(512 * MIB as u64)
                    .le(&(32 * MIB as u64))
            };
            if near(full, before) && near(full, after) {
                return Ok(());
            }
            seen.push([before, full, after]);
        }
        panic!("the numbers do not follow: {seen:?}");
    }
}
