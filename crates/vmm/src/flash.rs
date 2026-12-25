//! The flash chip with the UEFI firmware, right below 4 GiB. Its first part
//! holds the variables, for example the boot entries, which the guest changes.
//!
//! The guest reads and runs both parts as ordinary read-only memory. Only its
//! writes get here. They are commands of Intel's flash chips (CFI command set
//! 1), as far as the firmware's driver uses them.
use crate::machine::Ram;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    ops::Range,
    os::windows::fs::FileExt,
    path::Path,
    time::{Duration, Instant},
};

pub const SIZE: usize = 4 << 20;
pub const BASE: u64 = (1 << 32) - SIZE as u64;
/// Size of the part with the variables. It depends on how OVMF was built.
pub const VARS: usize = 528 << 10;
const BLOCK: usize = 4096;
/// How long the file may lag behind on the drive after the last change.
const SETTLE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum Command {
    #[default]
    Read,
    Status,
    Program,
    Erase,
}

pub struct Flash {
    file: File,
    command: Command,
    /// What the file does not have yet. Bytes arrive one by one.
    pending: Range<usize>,
    changed: Option<Instant>,
}

impl Flash {
    /// Put the firmware and the variables from this file into the guest's
    /// memory.
    pub fn load(ram: &Ram, code: &[u8], vars: &Path) -> Result<Self> {
        ram.put_flash(0, &Self::read_file(vars)?)?;
        ram.put_flash(VARS, code)?;
        Self::new(vars)
    }

    /// Continue with a guest whose memory was restored. It only fits to the
    /// variables that it has seen.
    pub fn resume(ram: &Ram, vars: &Path) -> Result<Self> {
        let mut seen = vec![0; VARS];
        ram.get_flash(0, &mut seen)?;
        ensure!(
            Self::read_file(vars)? == seen,
            "the UEFI variables have changed since the VM was suspended"
        );
        Self::new(vars)
    }

    fn read_file(path: &Path) -> Result<Vec<u8>> {
        let vars = fs::read(path).context("read the UEFI variables")?;
        ensure!(vars.len() == VARS, "the UEFI variables are damaged");
        Ok(vars)
    }

    fn new(vars: &Path) -> Result<Self> {
        Ok(Self {
            file: Self::open(vars)?,
            command: Command::Read,
            pending: 0..0,
            changed: None,
        })
    }

    fn open(vars: &Path) -> Result<File> {
        let file = File::options().write(true).open(vars);
        file.context("open the UEFI variables")
    }

    /// Write to this copy of the file from now on. The old one must be complete.
    pub fn move_to(&mut self, vars: &Path) -> Result<()> {
        ensure!(self.changed.is_none(), "unsaved UEFI variables");
        self.file = Self::open(vars)?;
        Ok(())
    }

    /// The contents are part of the guest's memory.
    pub fn save(&self) -> Command {
        self.command
    }

    pub fn restore(&mut self, command: Command) {
        self.command = command;
    }

    /// Whether the guest can read the variables. Otherwise it reads the status
    /// of the chip in their place.
    pub fn is_readable(&self) -> bool {
        self.command != Command::Status
    }

    pub fn contains(gpa: u64) -> bool {
        (BASE..BASE + SIZE as u64).contains(&gpa)
    }

    /// The guest only gets here for reads while it asks for the status, which
    /// never reports a problem.
    pub fn read(&self, data: &mut [u8]) {
        data.fill(0);
    }

    pub fn write(&mut self, ram: &Ram, gpa: u64, data: &[u8]) -> Result<()> {
        let at = (gpa - BASE) as usize;
        if at >= VARS {
            return Ok(()); // The firmware itself is write-protected.
        }
        let &[value] = data else {
            return Ok(());
        };
        self.command = match (self.command, value) {
            (Command::Program, value) => {
                ram.put_flash(at, &[value])?;
                self.changed(ram, at..at + 1)?;
                Command::Read
            }
            (Command::Erase, 0xd0) => {
                let block = at - at % BLOCK;
                ram.put_flash(block, &[0xff; BLOCK])?;
                self.changed(ram, block..block + BLOCK)?;
                Command::Read
            }
            (_, 0x10 | 0x40) => Command::Program,
            (_, 0x20) => Command::Erase,
            (_, 0x70) => Command::Status,
            _ => {
                self.write_file(ram)?;
                Command::Read
            }
        };
        Ok(())
    }

    /// The file receives all changes in the order in which the guest made them.
    /// The firmware relies on this to survive a power cut.
    fn changed(&mut self, ram: &Ram, range: Range<usize>) -> Result<()> {
        if self.pending.end != range.start {
            self.write_file(ram)?;
            self.pending = range;
        } else {
            self.pending.end = range.end;
        }
        self.changed = Some(Instant::now());
        Ok(())
    }

    fn write_file(&mut self, ram: &Ram) -> Result<()> {
        let range = std::mem::take(&mut self.pending);
        if range.is_empty() {
            return Ok(());
        }
        let mut data = vec![0; range.len()];
        ram.get_flash(range.start, &mut data)?;
        let mut at = range.start as u64;
        let mut rest = data.as_slice();
        while !rest.is_empty() {
            let n = self
                .file
                .seek_write(rest, at)
                .context("save the UEFI variables")?;
            ensure!(n > 0, "could not save the UEFI variables");
            at += n as u64;
            rest = &rest[n..];
        }
        Ok(())
    }

    /// Call this regularly while the guest runs.
    pub fn poll(&mut self, ram: &Ram) -> Result<()> {
        if self.changed.is_some_and(|at| at.elapsed() > SETTLE) {
            self.sync(ram)?;
        }
        Ok(())
    }

    /// Bring all changes to the drive.
    pub fn sync(&mut self, ram: &Ram) -> Result<()> {
        self.write_file(ram)?;
        if self.changed.is_some() {
            self.file.sync_data().context("save the UEFI variables")?;
            self.changed = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: [u8; 16] = *b"firmware is here";

    fn flash(ram: &Ram, vars: &Path) -> Result<Flash> {
        let mut flash = Flash::load(ram, &CODE, vars)?;
        // Take over the file at once, so that the tests see each step.
        flash.changed = None;
        Ok(flash)
    }

    fn program(flash: &mut Flash, ram: &Ram, at: usize, data: &[u8]) -> Result<()> {
        for (i, &byte) in data.iter().enumerate() {
            let gpa = BASE + (at + i) as u64;
            for value in [0x10, byte] {
                flash.write(ram, gpa, &[value])?;
            }
        }
        Ok(())
    }

    #[test]
    fn variables_reach_the_file_in_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("vars.fd");
        fs::write(&path, vec![0xff; VARS])?;
        let ram = Ram::new(1 << 20)?;
        let mut flash = flash(&ram, &path)?;
        let seen = |at: usize| -> Result<[u8; 4]> {
            let mut data = [0; 4];
            ram.get_flash(at, &mut data)?;
            Ok(data)
        };

        program(&mut flash, &ram, 100, b"data")?;
        assert_eq!(&seen(100)?, b"data");
        // The state of a variable is in front of it and changes last. Then the
        // file has everything before it.
        program(&mut flash, &ram, 90, &[0x3f])?;
        let file = fs::read(&path)?;
        assert_eq!((&file[100..104], file[90]), (&b"data"[..], 0xff));
        assert!(flash.move_to(&path).is_err());
        flash.sync(&ram)?;
        assert_eq!(fs::read(&path)?[90], 0x3f);

        // Only a complete command erases a block.
        let block = BASE + 4096;
        program(&mut flash, &ram, 4096 + 7, b"old")?;
        flash.write(&ram, block, &[0x20])?;
        flash.write(&ram, block, &[0xff])?;
        assert_eq!(&seen(4096 + 7)?, b"old\xff");
        flash.write(&ram, block, &[0x20])?;
        flash.write(&ram, block, &[0xd0])?;
        assert_eq!(seen(4096 + 7)?, [0xff; 4]);
        assert_eq!(&seen(100)?, b"data");
        flash.sync(&ram)?;
        assert!(fs::read(&path)?[4096..8192].iter().all(|&b| b == 0xff));

        // While the status is visible, the variables are not.
        flash.write(&ram, BASE, &[0x70])?;
        assert!(!flash.is_readable());
        let mut status = [0xaa; 2];
        flash.read(&mut status);
        assert_eq!(status, [0; 2]);
        flash.write(&ram, BASE, &[0xff])?;
        assert!(flash.is_readable());

        // The firmware is write-protected, and so is everything against writes
        // that no command announces.
        program(&mut flash, &ram, VARS, b"evil")?;
        flash.write(&ram, BASE + 100, b"evil")?;
        assert_eq!(&seen(VARS)?, b"firm");
        assert_eq!(&seen(100)?, b"data");
        Ok(())
    }

    #[test]
    fn memory_only_fits_to_its_variables() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let [path, copy] = ["vars.fd", "copy.fd"].map(|name| dir.path().join(name));
        fs::write(&path, vec![0xff; VARS])?;
        let ram = Ram::new(1 << 20)?;
        let mut flash = flash(&ram, &path)?;
        program(&mut flash, &ram, 5, b"before")?;
        flash.write(&ram, BASE, &[0x70])?;
        flash.sync(&ram)?;
        let saved = flash.save();

        // A snapshot leaves the old file alone.
        fs::copy(&path, &copy)?;
        flash.move_to(&copy)?;
        program(&mut flash, &ram, 5, b"after!")?;
        flash.sync(&ram)?;
        assert_eq!(fs::read(&path)?[5..11], *b"before");
        assert_eq!(fs::read(&copy)?[5..11], *b"after!");

        assert!(Flash::resume(&ram, &path).is_err());
        let mut flash = Flash::resume(&ram, &copy)?;
        flash.restore(saved);
        assert!(!flash.is_readable());
        fs::write(&copy, [0xff; 100])?;
        assert!(Flash::resume(&ram, &copy).is_err());
        Ok(())
    }
}
