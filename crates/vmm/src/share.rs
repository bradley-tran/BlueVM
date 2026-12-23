//! Host shared-folder session and dedicated FUSE worker thread for virtio-fs.
use crate::{
    fs::{Fs, FsBackend, FsCmd, FsDone},
    share_fs::AggregateFs,
};
use anyhow::Result;
use async_channel::{Receiver, Sender, bounded};
use bluevm_core::{SharedFolder, Vm, validate_shares};
use fuse::{ReplySender, Request, Session};
use std::{
    io::{self, IoSlice},
    sync::Arc,
    thread::{self, JoinHandle},
};

const CHANNEL_CAPACITY: usize = 512;

/// Holds validated shared-folder configuration across guest reboots.
pub struct ShareSession {
    shares: Vec<SharedFolder>,
}

impl ShareSession {
    pub fn new(vm: &Vm) -> Result<Self> {
        validate_shares(&vm.shares)?;
        if !vm.shares.is_empty() {
            // Fail fast at VM start if any host directory is missing or inaccessible.
            let _ = AggregateFs::new(&vm.shares)?;
        }
        Ok(Self {
            shares: vm.shares.clone(),
        })
    }

    pub fn is_active(&self) -> bool {
        !self.shares.is_empty()
    }

    pub(crate) fn device(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Option<Fs>> {
        if self.shares.is_empty() {
            return Ok(None);
        }
        let fs = AggregateFs::new(&self.shares)?;
        let session = Session::new(fs.clone());
        let (cmd_tx, cmd_rx) = bounded(CHANNEL_CAPACITY);
        let (done_tx, done_rx) = bounded(CHANNEL_CAPACITY);
        let worker = thread::Builder::new()
            .name("bluevm-fs".into())
            .spawn(move || worker_loop(fs, session, cmd_rx, done_tx, wake))?;
        Ok(Some(Fs::new(Box::new(WorkerBackend {
            cmd_tx: Some(cmd_tx),
            done_rx,
            worker: Some(worker),
        }))))
    }
}

struct WorkerBackend {
    cmd_tx: Option<Sender<FsCmd>>,
    done_rx: Receiver<FsDone>,
    worker: Option<JoinHandle<()>>,
}

impl FsBackend for WorkerBackend {
    fn send(&mut self, cmd: FsCmd) {
        if let Some(tx) = &self.cmd_tx
            && let Err(err) = tx.try_send(cmd)
        {
            tracing::warn!(%err, "virtio-fs command queue full");
        }
    }

    fn try_recv(&mut self) -> Option<FsDone> {
        self.done_rx.try_recv().ok()
    }
}

impl Drop for WorkerBackend {
    fn drop(&mut self) {
        self.cmd_tx.take();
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
                match Request::new(data.as_slice()) {
                    Ok(req) => session.dispatch(req, &mut reply, None),
                    Err(err) => tracing::warn!(%err, "invalid FUSE request"),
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
