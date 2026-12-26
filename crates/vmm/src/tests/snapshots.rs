//! Snapshots of a live guest that writes all the time, restored in mixed order.
use super::{suspend::*, *};
use bluevm_core::{Library, Uuid};
use std::{
    cell::Cell,
    fs::{self, OpenOptions},
    os::windows::fs::OpenOptionsExt,
    path::PathBuf,
    sync::{RwLock, atomic::AtomicU32, mpsc::Sender},
};

/// Runs as root in the live guest and writes files until it loses its power.
/// Each new content of `request` makes it check everything it has written.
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
last=start
for ((i = 1; ; i++)); do
    variable $((i - 1)) $i
    n=$((i % 6))
    head -c 32M /dev/urandom > /media/$n
    (cd /media && sha256sum $n > $n.sum)
    fstrim /media
    request=$(cat request)
    # From here on, the guest answers a new request in a later round.
    echo $i > round
    if [ "$request" != "$last" ]; then
        last=$request
        sync
        echo 3 > /proc/sys/vm/drop_caches
        (cd /media && sha256sum -c *.sum)
        umount /media
        e2fsck -fn /dev/vda
        mount /dev/vda /media
        echo "$request $i" > result
    fi
done
"#;

/// The snapshot to go back to when the VM stops, and whether to keep the
/// present state.
type Target = Mutex<Option<(Uuid, bool)>>;

struct Guest<'a> {
    lib: &'a Library,
    id: Uuid,
    work: &'a Path,
    tx: &'a Sender<Input>,
    display: &'a DisplayState,
    stops: &'a AtomicU32,
    live: &'a RwLock<Option<Live>>,
    target: &'a Target,
    requests: Cell<u32>,
}

impl Guest<'_> {
    fn dir(&self) -> PathBuf {
        self.lib.dir(self.id)
    }

    fn wait(&self, what: &str, seconds: u64, mut done: impl FnMut() -> bool) -> Result<()> {
        wait(what, seconds, || {
            done() || self.work.join("finished").exists()
        })?;
        ensure!(!self.work.join("finished").exists(), "the workload failed");
        Ok(())
    }

    fn round(&self) -> u32 {
        let text = fs::read_to_string(self.work.join("round")).unwrap_or_default();
        text.trim().parse().unwrap_or(0)
    }

    /// Let the guest write for a while, and stop somewhere in its next round.
    fn write(&self) -> Result<u32> {
        let before = self.round();
        self.wait("the workload stopped", 60, || self.round() != before)?;
        let part = u64::from(self.requests.get() * 379 % 700);
        std::thread::sleep(Duration::from_millis(part));
        Ok(self.round())
    }

    /// Check all files of the guest, and return the round in which it did.
    fn verify(&self) -> Result<u32> {
        let request = self.requests.get() + 1;
        self.requests.set(request);
        fs::write(self.work.join("request"), format!("{request}"))?;
        let mut round = 0;
        self.wait("the guest did not check its files", 60, || {
            let text = fs::read_to_string(self.work.join("result")).unwrap_or_default();
            let mut words = text.split_whitespace().map(|word| word.parse().ok());
            let answered = words.next().flatten() == Some(request);
            round = words.next().flatten().unwrap_or(0);
            answered && round > 0
        })?;
        Ok(round)
    }

    /// Take a snapshot as the runner does, and return why if it failed.
    fn snapshot(&self, name: &str) -> Result<Result<Uuid, String>> {
        *self.display.snapshot.lock().unwrap() = LiveSnapshot::Requested(name.into());
        let began = Instant::now();
        self.tx.send(Input::Snapshot)?;
        let state = || self.display.snapshot.lock().unwrap().clone();
        self.wait("the snapshot did not finish", 60, || !state().is_pending())?;
        eprintln!("{name}: {:?} after {:.2?}", state(), began.elapsed());
        Ok(match state() {
            LiveSnapshot::Failed(error) => Err(error),
            _ => Ok(self.lib.get(self.id)?.snapshot(name)?.id),
        })
    }

    fn take(&self, name: &str) -> Result<Uuid> {
        self.snapshot(name)?.map_err(anyhow::Error::msg)
    }

    /// Go back in one step, as `control::restore` does it. The guest then has
    /// to continue in the round after `round`.
    fn restore(&self, target: Uuid, keep: bool, round: u32) -> Result<()> {
        let stops = self.stops.load(Ordering::Acquire);
        *self.target.lock().unwrap() = Some((target, keep));
        let began = Instant::now();
        self.tx.send(match keep {
            true => Input::Suspend,
            false => Input::Force,
        })?;
        self.wait("the VM did not stop", 60, || {
            self.stops.load(Ordering::Acquire) > stops
        })?;
        let now = self.verify()?;
        eprintln!(
            "back at round {round}, checked in round {now}, {:.2?}",
            began.elapsed()
        );
        // Another request can already be under way.
        ensure!(
            (round + 1..=round + 3).contains(&now),
            "the memory is not from round {round}"
        );
        Ok(())
    }

    /// Take a snapshot while another program holds a file that it needs.
    fn blocked(&self, name: &str, block: impl FnOnce() + Send) -> Result<Result<Uuid, String>> {
        std::thread::scope(|scope| {
            let blocker = scope.spawn(block);
            let result = self.snapshot(name);
            blocker.join().unwrap();
            result
        })
    }

    fn memory_files(&self) -> Vec<PathBuf> {
        files(&self.dir(), "memory-")
    }
}

fn files(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).unwrap().filter_map(Result::ok);
    entries
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with(prefix)
        })
        .collect()
}

/// Nobody else can open, replace or delete the file until this is dropped.
fn hold(path: &Path, create: bool) -> Option<fs::File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(create)
        .create(create)
        .share_mode(0);
    options.open(path).ok()
}

/// Each step without a pause, because some take less than a millisecond.
fn soon(mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() && began.elapsed() < Duration::from_secs(60) {
        std::hint::spin_loop();
    }
}

fn fail_each_step(guest: &Guest) -> Result<()> {
    let dir = guest.dir();
    let config = dir.join("vm.json");
    let unchanged = |step: &str, result: Result<Uuid, String>, text: &str| -> Result<()> {
        let error = result.err().with_context(|| format!("{step} worked"))?;
        ensure!(error.contains(text), "{step}: {error}");
        ensure!(guest.lib.get(guest.id)?.snapshots().is_empty());
        ensure!(guest.memory_files().is_empty() && files(&dir, "layer-").is_empty());
        ensure!(files(&dir, "saved.").is_empty(), "{step} left its state");
        guest.verify()?;
        guest.write()?;
        Ok(())
    };

    let held = hold(&dir.join("saved.tmp"), true).context("hold the state file")?;
    let result = guest.snapshot("no state")?;
    drop(held);
    fs::remove_file(dir.join("saved.tmp"))?;
    unchanged("the state", result, "unfinished saved state")?;

    // The state is complete, but the VM does not become suspended.
    let result = guest.blocked("not suspended", || {
        let state = dir.join("saved.state");
        soon(|| state.exists());
        let _held = hold(&config, false).expect("hold vm.json");
        soon(|| !state.exists());
    })?;
    unchanged("vm.json", result, "os error")?;

    // The VM is suspended, and the snapshot gets its files but no entry.
    let result = guest.blocked("no entry", || {
        soon(|| !files(&dir, "memory-").is_empty());
        let _held = hold(&config, false).expect("hold vm.json");
        soon(|| files(&dir, "memory-").is_empty());
    })?;
    unchanged("the entry", result, "os error")?;

    // The snapshot is complete, but the VM cannot open its disk again. The base
    // is free for a moment after the new layer has been created.
    let round = guest.write()?;
    let stops = guest.stops.load(Ordering::Acquire);
    let report = dir.join(ERROR);
    ensure!(!report.exists());
    let result = guest.blocked("no disk", || {
        let mut held = None;
        soon(|| !files(&dir, "layer-").is_empty());
        soon(|| {
            held = hold(&dir.join("disk.raw"), false);
            held.is_some()
        });
        soon(|| report.exists());
    })?;
    result.map_err(anyhow::Error::msg)?;
    guest.wait("the VM was not suspended", 30, || {
        guest.stops.load(Ordering::Acquire) > stops
    })?;
    ensure!(fs::read_to_string(&report)?.contains("The VM is suspended"));
    fs::remove_file(report)?;
    ensure!((round + 1..=round + 3).contains(&guest.verify()?));
    Ok(())
}

fn drive(guest: &Guest) -> Result<()> {
    fs::write(guest.work.join("request"), "start")?;
    start_script(guest.tx, guest.work)?;
    {
        // Snapshots need an installed system. The guest still runs from its ISO.
        let live = guest.live.read().unwrap();
        let live = live.as_ref().context("the VM has stopped")?;
        let mut lease = live.lease.lock().unwrap();
        lease.vm.installed = true;
        lease.save()?;
    }
    guest.write()?;
    eprintln!("== Failures");
    fail_each_step(guest)?;

    eprintln!("== Snapshots");
    let mut taken = Vec::new();
    for n in 0..6 {
        let round = guest.write()?;
        taken.push((guest.take(&format!("snapshot {n}"))?, round));
        guest.verify()?;
    }
    ensure!(guest.lib.get(guest.id)?.depth() == 7);

    eprintln!("== Restore");
    let present = guest.write()?;
    for (step, n) in [2, 0, 5, 2, 1, 4].into_iter().enumerate() {
        let (id, round) = taken[n];
        guest.restore(id, step == 0, round)?;
        guest.write()?;
    }
    let vm = guest.lib.get(guest.id)?;
    let kept = &vm.snapshots()[0];
    ensure!(kept.name.starts_with("Before restore") && kept.memory.is_some());
    guest.restore(kept.id, false, present)?;

    eprintln!("== Another branch, and deletion while the guest runs");
    let (first, round) = taken[0];
    guest.restore(first, false, round)?;
    let round = guest.write()?;
    let branch = guest.take("branch")?;
    guest.verify()?;
    let files = guest.memory_files().len();
    let live = guest.live.read().unwrap();
    let sessions = live.as_ref().context("the VM has stopped")?;
    for id in [taken[3].0, first] {
        let delete = Edit::DeleteSnapshot(id);
        edit(
            &sessions.lease,
            &sessions.network,
            &sessions.shares,
            &sessions.discs,
            delete,
        )?;
    }
    drop(live);
    ensure!(guest.memory_files().len() == files - 2);
    guest.verify()?;
    guest.restore(taken[5].0, false, taken[5].1)?;
    guest.restore(branch, false, round)
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_snapshots() -> Result<()> {
    let test = "tests::snapshots::live_snapshots";
    supervised(test, [4], 600, |dir, cpus| {
        let work = tempfile::tempdir_in(dir)?;
        fs::write(work.path().join("go"), WORKLOAD)?;
        let lib = Library::at(dir.join("library"))?;
        let id = live_vm(&lib, cpus, work.path())?;
        let target = Target::default();
        let driven = drive_live(
            &lib,
            id,
            |tx, display, stops, live| {
                drive(&Guest {
                    lib: &lib,
                    id,
                    work: work.path(),
                    tx,
                    display,
                    stops,
                    live,
                    target: &target,
                    requests: Cell::new(0),
                })
            },
            unseen,
            |exit| match target.lock().unwrap().take() {
                Some((target, keep)) => lib.restore_snapshot(id, target, keep).map(|_| true),
                None => Ok(exit == Exit::Suspended),
            },
        );
        let read = |path: PathBuf| fs::read_to_string(path).unwrap_or_default();
        let output = read(work.path().join("output"));
        let log = read(lib.dir(id).join(LOG));
        driven.with_context(|| format!("Guest output follows\n{output}\n{log}"))?;
        ensure!(!kernel_problem(&log), "Guest log follows\n{log}");

        // Nothing stays without a snapshot that needs it.
        for snapshot in lib.get(id)?.snapshots() {
            lib.delete_snapshot(id, snapshot.id)?;
        }
        let layers = files(&lib.dir(id), "layer-").len();
        ensure!(files(&lib.dir(id), "memory-").is_empty() && layers == lib.get(id)?.depth());
        let vars = usize::from(firmware() == Firmware::Uefi);
        ensure!(files(&lib.dir(id), "vars-").len() == vars);
        Ok(())
    })
}
