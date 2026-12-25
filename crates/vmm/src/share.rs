//! Host shared-folder session and dedicated FUSE worker thread for virtio-fs.
use crate::{
    ask,
    fs::{Fs, FsBackend, FsCmd, FsDone},
    lock,
    share_fs::{AggregateFs, ShareVolume},
};
use anyhow::{Context, Result, ensure};
use async_channel::{Receiver, Sender, bounded};
use bluevm_core::{SharedFolder, Vm, validate_shares};
use fuse::{
    ReplySender, Request, Session,
    protocol::{FUSE_LOOKUP, fuse_in_header},
};
use std::{
    io::{self, IoSlice},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};

const CHANNEL_CAPACITY: usize = 512;

/// Holds validated shared-folder configuration across guest reboots.
pub struct ShareSession {
    live: Mutex<Live>,
    /// The guest shows all folders as one drive.
    drive: bool,
}

struct Live {
    shares: Vec<SharedFolder>,
    guest: Guest,
}

enum Guest {
    /// The thread that answers the current boot, if one runs.
    Worker(Option<Sender<FsCmd>>),
    /// The guest was suspended by an older version, which only had the device
    /// if there were folders.
    NoDevice,
}

/// Changed folders that are open but not shared yet.
pub(crate) struct Folders {
    shares: Vec<SharedFolder>,
    opened: Vec<ShareVolume>,
}

impl ShareSession {
    pub fn new(vm: &Vm) -> Result<Self> {
        validate_shares(&vm.shares)?;
        // Fail fast at VM start if any host directory is missing or inaccessible.
        let _ = AggregateFs::new(&vm.shares)?;
        Ok(Self {
            live: Mutex::new(Live {
                shares: vm.shares.clone(),
                guest: Guest::Worker(None),
            }),
            drive: vm.windows.is_some(),
        })
    }

    /// Open new folders. Nothing changes before `commit`.
    pub(crate) fn prepare(&self, shares: &[SharedFolder]) -> Result<Folders> {
        let live = lock(&self.live);
        let opened = shares.iter().filter(|share| !live.shares.contains(share));
        Ok(Folders {
            shares: shares.to_vec(),
            opened: opened.map(ShareVolume::open).collect::<Result<_>>()?,
        })
    }

    /// Switch to other folders. The files of those that are gone are closed when
    /// this returns. After an error the next boot of the guest still gets the
    /// new ones.
    pub(crate) fn commit(&self, Folders { shares, opened }: Folders) -> Result<()> {
        let mut live = lock(&self.live);
        if live.shares == shares {
            return Ok(());
        }
        live.shares = shares.clone();
        match &live.guest {
            Guest::Worker(None) => (),
            Guest::Worker(Some(worker)) => {
                ask(worker, |reply| FsCmd::Update(shares, opened, reply))
                    .context("the shared folders are busy")?;
            }
            Guest::NoDevice => ensure!(
                shares.is_empty(),
                "the guest started without support for shared folders"
            ),
        }
        Ok(())
    }

    /// The device of a guest that was suspended without one.
    pub(crate) fn no_device(&self) {
        lock(&self.live).guest = Guest::NoDevice;
    }

    pub(crate) fn device(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Fs> {
        let mut live = lock(&self.live);
        let fs = AggregateFs::new(&live.shares)?.with_drive(self.drive);
        let session = Session::new(fs.clone());
        let (cmd_tx, cmd_rx) = bounded(CHANNEL_CAPACITY);
        let (done_tx, done_rx) = bounded(CHANNEL_CAPACITY);
        let worker = thread::Builder::new()
            .name("bluevm-fs".into())
            .spawn(move || worker_loop(fs, session, cmd_rx, done_tx, wake))?;
        live.guest = Guest::Worker(Some(cmd_tx.clone()));
        Ok(Fs::new(Box::new(WorkerBackend {
            cmd_tx,
            done_rx,
            worker: Some(worker),
        })))
    }
}

struct WorkerBackend {
    cmd_tx: Sender<FsCmd>,
    done_rx: Receiver<FsDone>,
    worker: Option<JoinHandle<()>>,
}

impl FsBackend for WorkerBackend {
    fn send(&mut self, cmd: FsCmd) {
        if let Err(err) = self.cmd_tx.try_send(cmd) {
            tracing::warn!(%err, "virtio-fs command queue full");
        }
    }

    fn try_recv(&mut self) -> Option<FsDone> {
        self.done_rx.try_recv().ok()
    }
}

impl Drop for WorkerBackend {
    fn drop(&mut self) {
        // The session also has a sender, so dropping this one would not do.
        self.cmd_tx.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct VecReplySender {
    buf: Vec<u8>,
    max_len: usize,
}

impl VecReplySender {
    fn new(max_len: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_len,
        }
    }
}

impl ReplySender for VecReplySender {
    fn send(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<()> {
        let total = bufs
            .iter()
            .try_fold(0usize, |acc, s| acc.checked_add(s.len()));
        let Some(total) = total.filter(|&n| n <= self.max_len) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "FUSE reply exceeds guest buffer",
            ));
        };
        self.buf.clear();
        self.buf.reserve(total);
        for slice in bufs {
            self.buf.extend_from_slice(slice);
        }
        Ok(())
    }
}

/// The request's ID and the folder of a lookup of ".". Windows opens the root
/// of its drive with it. Linux never asks for that name, and `fuse` refuses it.
fn looks_up_itself(request: &[u8]) -> Option<(u64, u64)> {
    let field = |at| {
        Some(u64::from_le_bytes(
            request.get(at..at + 8)?.try_into().ok()?,
        ))
    };
    let lookup = request.get(4..8)? == FUSE_LOOKUP.to_le_bytes();
    let itself = request.get(size_of::<fuse_in_header>()..)? == b".\0";
    (lookup && itself).then_some((field(8)?, field(16)?))
}

fn worker_loop(
    fs: AggregateFs,
    session: Session,
    cmd_rx: Receiver<FsCmd>,
    done_tx: Sender<FsDone>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    while let Ok(cmd) = cmd_rx.recv_blocking() {
        match cmd {
            FsCmd::Reset => session.destroy(),
            FsCmd::Update(shares, opened, reply) => {
                fs.update(&shares, opened);
                let _ = reply.send(());
            }
            // The device waits for these, so no request can overlap them.
            FsCmd::Save(reply) => {
                let _ = reply.send(fs.save(session.save_state()));
            }
            FsCmd::Restore(saved, reply) => {
                let result = fs
                    .restore(*saved)
                    .and_then(|state| Ok(session.restore_state(state)?));
                let _ = reply.send(result);
            }
            FsCmd::Request {
                generation,
                seq,
                data,
                max_reply,
            } => {
                let mut reply = VecReplySender::new(max_reply);
                let itself = looks_up_itself(&data).filter(|_| session.is_initialized());
                if let Some((unique, node)) = itself {
                    let sent = match fs.lookup_itself(node) {
                        Ok(entry) => reply.send_arg(unique, entry),
                        Err(err) => reply.send_error(unique, err.value()),
                    };
                    if let Err(err) = sent {
                        tracing::warn!(%err, "cannot answer a FUSE request");
                    }
                } else {
                    match Request::new(data.as_slice()) {
                        Ok(req) => session.dispatch(req, &mut reply, None),
                        Err(err) => tracing::warn!(%err, "invalid FUSE request"),
                    }
                }
                if done_tx
                    .send_blocking(FsDone {
                        generation,
                        seq,
                        reply: reply.buf,
                    })
                    .is_err()
                {
                    break;
                }
                wake();
            }
        }
    }
}
