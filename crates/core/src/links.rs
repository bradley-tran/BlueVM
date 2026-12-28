//! Connections between the runners of a network, which carry the frames of
//! their guests.
//!
//! Each runner has a named pipe, and connects to those of all other members
//! that run. A connection carries frames in one direction only, so the other
//! runner answers a new connection with one of its own. Therefore it does not
//! matter who starts first.
use crate::{Library, Member, Uuid, Vm, control::listen};
use anyhow::{Context, Result, ensure};
use async_channel::{Sender, TrySendError};
use std::{
    collections::{HashMap, hash_map::Entry},
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer},
    runtime::Runtime,
    sync::mpsc,
    time::{sleep, timeout},
};
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

/// An Ethernet frame without its checksum.
pub const MAX_FRAME: usize = 1514;
/// Frames that wait for a slow member. More are lost, as on any network.
const QUEUE: usize = 1024;
/// Frames in one write to a pipe.
const BATCH: usize = 64;
/// Each frame follows its length.
const PREFIX: usize = 2;
const LIMIT: Duration = Duration::from_secs(3);
/// A runner that has gone can already be on its way back.
const RETRY: Duration = Duration::from_secs(1);
/// Names of members are at most this old.
const FRESH: Duration = Duration::from_secs(1);

fn name(id: Uuid) -> String {
    format!(r"\\.\pipe\BlueVM-net-v1-{id}")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Accept = dyn Fn(&Member, &[u8]) -> Option<Vec<u8>> + Send + Sync;

/// Where frames for the guest go.
#[derive(Clone)]
pub struct Inbox {
    /// Turns a frame from a member into what `frames` needs, or drops it.
    pub accept: Arc<Accept>,
    pub frames: Sender<Vec<u8>>,
    /// Called after new frames.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

/// A connection to another member.
struct Link {
    frames: mpsc::Sender<Vec<u8>>,
    /// The other runner answers.
    open: bool,
    /// The other runner has started since the last attempt.
    again: bool,
}

struct Hub {
    lib: Library,
    id: Uuid,
    network: String,
    members: Mutex<Arc<[Member]>>,
    /// When the members were read. Whoever reads them holds this.
    read: Mutex<Option<Instant>>,
    links: Mutex<HashMap<Uuid, Link>>,
    inbox: Mutex<Option<Inbox>>,
}

/// The connections of a running VM. They stay open when its guest restarts.
pub struct Links {
    hub: Arc<Hub>,
    runtime: Runtime,
}

impl Links {
    /// Connect a VM to its network, if it is in one.
    pub fn open(lib: &Library, vm: &Vm) -> Result<Option<Self>> {
        let Some(joined) = vm.network.active() else {
            return Ok(None);
        };
        let hub = Arc::new(Hub {
            lib: lib.clone(),
            id: vm.id,
            network: joined.name.clone(),
            members: Mutex::new(Arc::new([])),
            read: Mutex::new(None),
            links: Mutex::default(),
            inbox: Mutex::default(),
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("bluevm-links")
            .enable_all()
            .build()?;
        // Others can connect before this runner looks for them.
        let entered = runtime.enter();
        let pipe = first(vm.id).context("join the network of the VM")?;
        drop(entered);
        hub.refresh(Duration::ZERO)?;
        runtime.spawn(hub.clone().serve(pipe));
        let members = hub.members();
        runtime.block_on(async {
            for member in members.iter().filter(|m| m.id != vm.id) {
                hub.dial(member.id);
            }
        });
        tracing::info!(network = hub.network, members = members.len(), "joined");
        Ok(Some(Self { hub, runtime }))
    }

    /// All members, also those that do not run and this VM itself.
    pub fn members(&self) -> Arc<[Member]> {
        self.hub.members()
    }

    /// Whether frames can reach a member.
    pub fn reaches(&self, id: Uuid) -> bool {
        lock(&self.hub.links).get(&id).is_some_and(|link| link.open)
    }

    /// Send a frame to one member, or to all. It is lost if there is no room.
    pub fn send(&self, to: Option<Uuid>, frame: &[u8]) {
        for (id, link) in lock(&self.hub.links).iter() {
            if link.open && to.is_none_or(|to| to == *id) {
                let _ = link.frames.try_send(frame.to_vec());
            }
        }
    }

    /// From now on, frames go to this guest.
    pub fn attach(&self, inbox: Inbox) {
        *lock(&self.hub.inbox) = Some(inbox);
    }

    /// Answer a question about the members on another thread, because it can
    /// read their settings.
    pub fn ask(&self, answer: impl FnOnce(&[Member]) + Send + 'static) {
        let hub = self.hub.clone();
        self.runtime.spawn_blocking(move || {
            if let Err(error) = hub.refresh(FRESH) {
                tracing::warn!(%error, "cannot read the members of the network");
            }
            answer(&hub.members());
        });
    }
}

impl Hub {
    fn members(&self) -> Arc<[Member]> {
        lock(&self.members).clone()
    }

    fn member(&self, id: Uuid) -> Option<Member> {
        self.members().iter().find(|m| m.id == id).cloned()
    }

    /// Read the members again unless that was done a short time ago.
    fn refresh(&self, age: Duration) -> Result<()> {
        let mut read = lock(&self.read);
        if read.is_none_or(|at| at.elapsed() >= age) {
            let members = self.lib.members(&self.network)?;
            *lock(&self.members) = members.into();
            *read = Some(Instant::now());
        }
        Ok(())
    }

    /// Connect to a member unless there is a connection.
    fn dial(self: &Arc<Self>, to: Uuid) {
        match lock(&self.links).entry(to) {
            Entry::Occupied(mut link) => link.get_mut().again = true,
            Entry::Vacant(place) => {
                let (tx, rx) = mpsc::channel(QUEUE);
                place.insert(Link {
                    frames: tx,
                    open: false,
                    again: false,
                });
                tokio::spawn(self.clone().transmit(to, rx));
            }
        }
    }

    fn set_open(&self, id: Uuid, open: bool) {
        if let Some(link) = lock(&self.links).get_mut(&id) {
            link.open = open;
        }
    }

    /// Keep a connection for as long as the other runner exists.
    async fn transmit(self: Arc<Self>, to: Uuid, mut frames: mpsc::Receiver<Vec<u8>>) {
        loop {
            match connect(to).await {
                Ok(pipe) => {
                    while frames.try_recv().is_ok() {}
                    if let Err(error) = self.write(to, pipe, &mut frames).await {
                        tracing::debug!(%error, %to, "lost a member of the network");
                    }
                    self.set_open(to, false);
                    sleep(RETRY).await;
                }
                Err(error) => {
                    if error.kind() != io::ErrorKind::NotFound {
                        tracing::warn!(%error, %to, "cannot reach a member of the network");
                    }
                    let mut links = lock(&self.links);
                    let again = links.get_mut(&to).map(|link| &mut link.again);
                    if !again.is_some_and(std::mem::take) {
                        links.remove(&to);
                        return;
                    }
                }
            }
        }
    }

    async fn write(
        &self,
        to: Uuid,
        mut pipe: NamedPipeClient,
        frames: &mut mpsc::Receiver<Vec<u8>>,
    ) -> io::Result<()> {
        pipe.write_all(self.id.as_bytes()).await?;
        self.set_open(to, true);
        tracing::info!(%to, "connected to a member of the network");
        let mut batch = Vec::with_capacity(BATCH);
        let mut bytes = Vec::with_capacity(BATCH * (PREFIX + MAX_FRAME));
        let mut nothing = [0];
        loop {
            tokio::select! {
                _ = frames.recv_many(&mut batch, BATCH) => (),
                // The other side never writes, so this is the end.
                result = pipe.read(&mut nothing) => return result.map(|_| ()),
            }
            bytes.clear();
            for frame in batch.drain(..) {
                bytes.extend((frame.len() as u16).to_le_bytes());
                bytes.extend(frame);
            }
            pipe.write_all(&bytes).await?;
        }
    }

    async fn serve(self: Arc<Self>, mut next: NamedPipeServer) {
        loop {
            let result = async {
                next.connect().await?;
                listen(&name(self.id), false)
            };
            match result.await {
                Ok(pipe) => {
                    let peer = std::mem::replace(&mut next, pipe);
                    let hub = self.clone();
                    tokio::spawn(async move {
                        if let Err(error) = hub.receive(peer).await {
                            tracing::debug!(%error, "a member left the network");
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "cannot accept a member of the network");
                    let _ = next.disconnect();
                    sleep(RETRY).await;
                }
            }
        }
    }

    async fn receive(self: Arc<Self>, mut pipe: NamedPipeServer) -> Result<()> {
        let mut id = [0; 16];
        timeout(LIMIT, pipe.read_exact(&mut id)).await??;
        let from = Uuid::from_bytes(id);
        // It can have a new address since it ran the last time.
        let hub = self.clone();
        tokio::task::spawn_blocking(move || hub.refresh(Duration::ZERO)).await??;
        ensure!(
            from != self.id && self.member(from).is_some(),
            "{from} is not in this network"
        );
        self.dial(from);

        let mut buffer = vec![0; 2 * BATCH * (PREFIX + MAX_FRAME)];
        let mut filled = 0;
        loop {
            let len = pipe.read(&mut buffer[filled..]).await?;
            ensure!(len != 0, "{from} has stopped");
            filled += len;
            let used = self.deliver(from, &buffer[..filled]).await?;
            buffer.copy_within(used..filled, 0);
            filled -= used;
        }
    }

    /// Give all complete frames to the guest, and wait while it has no room.
    /// Returns the length of what is done.
    async fn deliver(&self, from: Uuid, bytes: &[u8]) -> Result<usize> {
        let member = self.member(from).context("the member has left")?;
        let inbox = lock(&self.inbox).clone();
        let mut new = false;
        let mut at = 0;
        while let Some(prefix) = bytes[at..].first_chunk::<PREFIX>() {
            let len = usize::from(u16::from_le_bytes(*prefix));
            ensure!(len <= MAX_FRAME, "{from} sent an invalid frame");
            let Some(frame) = bytes[at + PREFIX..].get(..len) else {
                break;
            };
            at += PREFIX + len;
            let Some(inbox) = &inbox else { continue };
            let Some(packet) = (inbox.accept)(&member, frame) else {
                continue;
            };
            new = true;
            // The guest has restarted if the channel is closed.
            if let Err(TrySendError::Full(packet)) = inbox.frames.try_send(packet) {
                (inbox.wake)();
                let _ = inbox.frames.send(packet).await;
            }
        }
        if let Some(inbox) = inbox.filter(|_| new) {
            (inbox.wake)();
        }
        Ok(at)
    }
}

/// The runner before can still be closing its pipe.
fn first(id: Uuid) -> Result<NamedPipeServer> {
    let started = Instant::now();
    loop {
        match listen(&name(id), true) {
            Err(_) if started.elapsed() < RETRY => {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

async fn connect(to: Uuid) -> io::Result<NamedPipeClient> {
    let started = Instant::now();
    loop {
        match ClientOptions::new().open(name(to)) {
            // Another member connects at this moment.
            Err(e)
                if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && started.elapsed() < LIMIT =>
            {
                sleep(Duration::from_millis(10)).await;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Joined, Network, tests::sample};
    use async_channel::{Receiver, bounded};

    fn add(lib: &Library, name: &str, network: &str) -> Result<Vm> {
        let mut vm = sample();
        vm.name = name.into();
        vm.installed = true;
        vm.network = Network {
            joined: Some(Joined::new(network)),
            ..Default::default()
        };
        vm.version = vm.needed_version();
        lib.insert(vm)
    }

    /// A running VM that notes who sent each frame.
    struct Guest {
        links: Links,
        frames: Receiver<Vec<u8>>,
    }

    fn start(lib: &Library, vm: &Vm) -> Result<Guest> {
        let links = Links::open(lib, vm)?.context("no network")?;
        let frames = attach(&links);
        Ok(Guest { links, frames })
    }

    fn attach(links: &Links) -> Receiver<Vec<u8>> {
        let (tx, frames) = bounded(256);
        links.attach(Inbox {
            accept: Arc::new(|member, frame| {
                (frame != b"bad").then(|| [member.name.as_bytes(), b":", frame].concat())
            }),
            frames: tx,
            wake: Arc::new(|| ()),
        });
        frames
    }

    fn wait(mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(10), "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn receive(frames: &Receiver<Vec<u8>>) -> String {
        wait(|| !frames.is_empty());
        String::from_utf8(frames.try_recv().unwrap()).unwrap()
    }

    fn connected(a: &Guest, b: &Guest) -> bool {
        a.links.reaches(b.links.hub.id) && b.links.reaches(a.links.hub.id)
    }

    fn library() -> Result<(tempfile::TempDir, Library)> {
        let root = tempfile::tempdir()?;
        let lib = Library::at(root.path().join("VMs"))?;
        Ok((root, lib))
    }

    #[test]
    fn members_find_each_other_in_any_order() -> Result<()> {
        let (_root, lib) = library()?;
        let vms = ["A", "B", "C"].map(|name| add(&lib, name, "lab").unwrap());
        let other = add(&lib, "Other", "test")?;
        let other = start(&lib, &other)?;
        // All at once, several times.
        for _ in 0..5 {
            let guests: Vec<_> = std::thread::scope(|scope| {
                let start = |vm| {
                    let lib = &lib;
                    scope.spawn(move || start(lib, vm).unwrap())
                };
                let starting: Vec<_> = vms.iter().map(start).collect();
                starting.into_iter().map(|t| t.join().unwrap()).collect()
            });
            let [a, b, c] = &guests[..] else { panic!() };
            wait(|| connected(a, b) && connected(b, c) && connected(a, c));
            a.links.send(None, b"all");
            for guest in [b, c] {
                assert_eq!(receive(&guest.frames), "A:all");
            }
            b.links.send(Some(vms[0].id), b"bad");
            b.links.send(Some(vms[0].id), b"one");
            b.links.send(Some(vms[2].id), b"two");
            assert_eq!(receive(&a.frames), "B:one");
            assert_eq!(receive(&c.frames), "B:two");
            assert!(guests.iter().all(|g| g.frames.is_empty()));
        }
        assert!(lock(&other.links.hub.links).is_empty());
        Ok(())
    }

    #[test]
    fn members_leave_and_return() -> Result<()> {
        let (_root, lib) = library()?;
        let [web, db] = ["Web", "db"].map(|name| add(&lib, name, "lab").unwrap());
        let a = start(&lib, &web)?;
        let b = start(&lib, &db)?;
        wait(|| connected(&a, &b));
        // Only one runner has the place of a VM.
        assert!(Links::open(&lib, &db).is_err());
        assert!(connected(&a, &b));
        drop(b);
        wait(|| !a.links.reaches(db.id));
        a.links.send(None, b"lost");
        // It comes back with another name.
        lib.apply(db.id, crate::Edit::Rename("Data base".into()))?;
        let b = start(&lib, &db)?;
        wait(|| connected(&a, &b));
        b.links.send(None, b"back");
        assert_eq!(receive(&a.frames), "Data base:back");
        assert!(b.frames.is_empty());

        // A guest that restarts gets the next frames.
        drop(a.frames);
        b.links.send(None, b"nobody");
        let frames = attach(&a.links);
        wait(|| {
            b.links.send(None, b"new");
            !frames.is_empty()
        });

        // Questions see changes, and new VMs, soon.
        let host = |hosts: &str| {
            let (tx, rx) = std::sync::mpsc::channel();
            a.links.ask(move |members| {
                let names: Vec<_> = members.iter().map(|m| m.host.as_str()).collect();
                let _ = tx.send(names.join(" "));
            });
            rx.recv().unwrap() == hosts
        };
        wait(|| host("web data-base"));
        add(&lib, "New", "lab")?;
        wait(|| host("web data-base new"));
        Ok(())
    }

    #[test]
    fn a_slow_member_does_not_stop_the_others() -> Result<()> {
        let (_root, lib) = library()?;
        let vms = ["A", "slow", "C"].map(|name| add(&lib, name, "lab").unwrap());
        let [a, slow, c] = [0, 1, 2].map(|n: usize| start(&lib, &vms[n]).unwrap());
        wait(|| connected(&a, &slow) && connected(&a, &c) && connected(&slow, &c));
        let full = vec![b'x'; MAX_FRAME];
        let drain = |guest: &Guest| {
            let mut count = 0;
            while guest.frames.try_recv().is_ok() {
                count += 1;
            }
            count
        };
        // More than all queues of the slow one can hold.
        for _ in 0..200 {
            for _ in 0..50 {
                a.links.send(None, &full);
            }
            let mut received = 0;
            wait(|| {
                received += drain(&c);
                received == 50
            });
        }
        // It keeps what had room, and then gets new ones.
        let mut kept = 0;
        wait(|| {
            let more = drain(&slow);
            kept += more;
            more == 0
        });
        assert!((256..9000).contains(&kept), "{kept} frames");
        a.links.send(None, b"new");
        wait(|| slow.frames.try_recv().is_ok_and(|f| f == b"A:new"));
        Ok(())
    }

    #[test]
    fn strangers_and_damaged_frames_are_refused() -> Result<()> {
        let (_root, lib) = library()?;
        let [web, db] = ["Web", "db"].map(|name| add(&lib, name, "lab").unwrap());
        let other = add(&lib, "Other", "test")?;
        let a = start(&lib, &web)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let say = |id: Uuid, rest: &[u8]| -> Result<()> {
            runtime.block_on(async {
                let mut pipe = connect(web.id).await?;
                pipe.write_all(id.as_bytes()).await?;
                pipe.write_all(rest).await?;
                timeout(LIMIT, pipe.read(&mut [0])).await?.ok();
                Ok(())
            })
        };
        let good = [2, 0, b'o', b'k'];
        for id in [Uuid::new_v4(), other.id, web.id] {
            say(id, &good)?;
        }
        assert!(a.frames.is_empty());
        let long = [&good[..], &(MAX_FRAME as u16 + 1).to_le_bytes(), &good].concat();
        say(db.id, &long)?;
        assert_eq!(receive(&a.frames), "db:ok");
        assert!(a.frames.is_empty());
        // It still listens.
        let b = start(&lib, &db)?;
        wait(|| connected(&a, &b));
        Ok(())
    }

    /// Run with `--ignored --nocapture` in a release build.
    #[test]
    #[ignore = "measures how fast this PC is"]
    fn throughput() -> Result<()> {
        let (_root, lib) = library()?;
        let vms = ["A", "B"].map(|name| add(&lib, name, "lab").unwrap());
        let [a, b] = [0, 1].map(|n: usize| start(&lib, &vms[n]).unwrap());
        wait(|| connected(&a, &b));
        let full = vec![1; MAX_FRAME];
        let (started, limit) = (Instant::now(), Duration::from_secs(3));
        let mut received = 0u64;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while started.elapsed() < limit {
                    let links = lock(&a.links.hub.links);
                    let room = links[&vms[1].id].frames.capacity();
                    drop(links);
                    for _ in 0..room {
                        a.links.send(None, &full);
                    }
                    std::thread::yield_now();
                }
            });
            while started.elapsed() < limit {
                received += u64::from(b.frames.try_recv().is_ok());
            }
        });
        let gbit = received as f64 * MAX_FRAME as f64 * 8.0 / 1e9;
        println!("{:.1} Gbit/s", gbit / limit.as_secs_f64());
        Ok(())
    }
}
