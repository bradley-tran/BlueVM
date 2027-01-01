//! Port forwards and shared folders that change while the VM runs.
use super::{
    suspend::{Change, drive_and_change_vm, start_script, unseen, wait},
    *,
};
use bluevm_core::{Forward, Library, NetworkMode, SharedFolder, Uuid};
use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
    sync::{atomic::AtomicU32, mpsc::Sender},
};

#[test]
fn an_edit_applies_completely_or_not_at_all() -> Result<()> {
    let root = tempfile::tempdir()?;
    let lib = Library::at(root.path().join("library"))?;
    let id = Uuid::new_v4();
    let dir = lib.dir(id);
    fs::create_dir(&dir)?;
    fs::write(dir.join("disk.raw"), [])?;
    let vm = serde_json::json!({
        "version": 1, "id": id, "name": "Test", "memory_mib": 2048, "disk_gib": 16,
        "iso": "unused.iso", "installed": true, "network": { "mode": "nat" },
    });
    fs::write(dir.join("vm.json"), vm.to_string())?;

    let lease = lib.acquire(id)?;
    let network = NetworkSession::new(&lib, &lease.vm)?;
    let shares = ShareSession::new(&lease.vm)?;
    let discs = DiscSession::new(false);
    let lease = Mutex::new(lease);
    let change = |change| edit(&lease, &network, &shares, &discs, change);
    let bind = |port: u16| TcpListener::bind(("127.0.0.1", port));
    let busy = bind(0)?;
    let busy_port = busy.local_addr()?.port();
    let free_port = bind(0)?.local_addr()?.port();
    let rule = |port| -> Forward { format!("{port}:22").parse().unwrap() };
    let share = |name: &str| SharedFolder {
        name: name.into(),
        path: root.path().join(name),
        read_only: true,
    };
    fs::create_dir(root.path().join("docs"))?;

    let replace = |port, name| Edit::Replace {
        forwards: vec![rule(port)],
        shares: vec![share(name)],
    };
    for bad in [
        replace(busy_port, "docs"),
        replace(free_port, "missing"),
        Edit::Network {
            mode: NetworkMode::Off,
            forwards: Some(vec![rule(free_port)]),
            joined: Default::default(),
        },
    ] {
        assert!(change(bad).is_err());
    }
    // The new configuration cannot be written.
    fs::create_dir(dir.join("vm.tmp"))?;
    assert!(change(replace(free_port, "docs")).is_err());
    fs::remove_dir(dir.join("vm.tmp"))?;
    for vm in [lib.get(id)?, lock(&lease).vm.clone()] {
        assert!(vm.network.forwards.is_empty() && vm.shares.is_empty());
    }
    drop(bind(free_port)?);

    // A request that crashed does not get in the way.
    std::thread::scope(|scope| {
        let crash = scope.spawn(|| {
            let _lease = lease.lock();
            panic!("expected in this test");
        });
        assert!(crash.join().is_err());
    });
    assert_eq!(change(replace(free_port, "docs"))?, None);
    let vm = lib.get(id)?;
    assert_eq!(vm.network.forwards, [rule(free_port)]);
    assert_eq!(vm.shares[0].name, "docs");
    assert!(bind(free_port).is_err());

    // Everything is saved, but this guest cannot see the folder.
    shares.no_device();
    let later = change(Edit::RemoveForward(rule(free_port)))?;
    assert_eq!(later, None);
    bind(free_port)?;
    fs::create_dir(root.path().join("more"))?;
    let later = change(Edit::AddShare(share("more")))?.unwrap();
    assert!(later.starts_with("The change applies when the guest restarts"));
    assert_eq!(lib.get(id)?.shares.len(), 2);

    // The name and the snapshots change while the guest runs on its layer.
    change(Edit::Rename("Renamed".into()))?;
    assert_eq!(lib.find("renamed")?.id, id);
    drop(change(Edit::Rename("-".into())).unwrap_err());
    let [layer, top] = [Uuid::new_v4(), Uuid::new_v4()];
    let mut vm = serde_json::to_value(lib.get(id)?)?;
    vm["version"] = 2.into();
    vm["storage"] = serde_json::json!({
        "active": [layer, top],
        "snapshots": [
            { "id": Uuid::new_v4(), "name": "old", "created_utc": "", "chain": [layer] },
            { "id": Uuid::new_v4(), "name": "base", "created_utc": "", "chain": [] },
        ],
    });
    lock(&lease).commit(serde_json::from_value(vm)?)?;
    for id in [layer, top] {
        fs::write(dir.join(format!("layer-{id}.vhdx")), [])?;
    }
    for left in [1, 0] {
        let snapshot = lib.get(id)?.snapshots()[0].id;
        assert_eq!(change(Edit::DeleteSnapshot(snapshot))?, None);
        assert_eq!(lib.get(id)?.snapshots().len(), left);
        assert!(change(Edit::DeleteSnapshot(snapshot)).is_err());
    }
    assert_eq!(lib.get(id)?.depth(), 2);
    assert!(dir.join(format!("layer-{layer}.vhdx")).exists());

    // An edit waits for a suspend and then leaves the saved VM alone.
    let error = std::thread::scope(|scope| {
        let mut lease = lock(&lease);
        let waiting = scope.spawn(|| change(Edit::RemoveShare("docs".into())));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!waiting.is_finished());
        lease.set_suspended(1).unwrap();
        drop(lease);
        waiting.join().unwrap().unwrap_err()
    });
    assert!(matches!(
        error.downcast_ref(),
        Some(InventoryError::Suspended)
    ));
    assert_eq!(lib.get(id)?.shares.len(), 2);
    Ok(())
}

/// Runs the commands that the test puts into the shared folder, one by one.
const COMMANDS: &str = r#"
cd /mnt/shared/work
mkdir running || exit
for n in $(seq 1000); do
    until [ -e command-$n ]; do sleep 0.1; done
    timeout 60 bash -ex command-$n > output-$n 2>&1
    echo $? > status
    mv status status-$n
done
"#;

/// Answers with the port that the client reached and what it sent.
const SERVER: &str = r#"
import socket, threading
def tcp(connection, port):
    while data := connection.recv(4096):
        connection.sendall(b"%d:" % port + data)
def listen(port):
    server = socket.create_server(("", port))
    while True:
        threading.Thread(target=tcp, args=(server.accept()[0], port)).start()
def udp(port):
    server = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    server.bind(("", port))
    while True:
        data, client = server.recvfrom(4096)
        server.sendto(b"%d:" % port + data if len(data) < 99 else data, client)
for port in 7000, 7001:
    threading.Thread(target=listen, args=(port,)).start()
    threading.Thread(target=udp, args=(port,)).start()
"#;

/// Tries to reach a TCP and a UDP port of Windows under the address that the
/// guest sees for its clients there.
const INTRUDER: &str = r#"
import socket, subprocess, sys
peers = subprocess.check_output(["ss", "-Htn", "state", "established", "sport = :7000"], text=True)
address = peers.split()[3].rsplit(":", 1)[0]
socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b"x", (address, int(sys.argv[2])))
try:
    socket.create_connection((address, int(sys.argv[1])), 3)
    print(address, "answers")
except OSError:
    print(address, "does not answer")
"#;

/// Appends to a file that stays open, and reports the first error.
const WRITER: &str = r#"
exec 3>>$1 2>$2
while echo line >&3; do sleep 0.05; done
"#;

struct Console<'a> {
    work: &'a Path,
    commands: u32,
}

impl Console<'_> {
    /// Run a command as root and return what it printed.
    fn run(&mut self, command: &str) -> Result<String> {
        self.commands += 1;
        let n = self.commands;
        let file = |name: &str| self.work.join(format!("{name}-{n}"));
        fs::write(self.work.join("command"), command)?;
        fs::rename(self.work.join("command"), file("command"))?;
        wait(command, 90, || file("status").exists())?;
        let output = fs::read_to_string(file("output"))?;
        let status = fs::read_to_string(file("status"))?;
        ensure!(status.trim() == "0", "{command} failed: {output}");
        // Without the trace of the commands.
        let lines = output.lines().filter(|line| !line.starts_with('+'));
        Ok(lines.collect::<Vec<_>>().join("\n"))
    }
}

fn ask_tcp(stream: &mut TcpStream, text: &str) -> Result<String> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(text.as_bytes())?;
    let mut buffer = [0; 100];
    let len = stream.read(&mut buffer)?;
    Ok(String::from_utf8(buffer[..len].to_vec())?)
}

fn dial(host: SocketAddr) -> std::io::Result<TcpStream> {
    TcpStream::connect_timeout(&host, Duration::from_secs(5))
}

/// Ask from a new client, which only accepts answers from the port it asks.
fn ask_udp(host: SocketAddr, data: &[u8]) -> Result<Vec<u8>> {
    let client = UdpSocket::bind("127.0.0.1:0")?;
    client.connect(host)?;
    client.set_read_timeout(Some(Duration::from_secs(5)))?;
    client.send(data)?;
    let mut buffer = [0; 2000];
    let len = client.recv(&mut buffer)?;
    Ok(buffer[..len].to_vec())
}

fn change_everything(
    host: &Path,
    tx: &Sender<Input>,
    suspended: &AtomicU32,
    change: &Change,
) -> Result<()> {
    let now = |edit: Edit| -> Result<()> {
        let name = format!("{edit:?}");
        let started = Instant::now();
        let later = change(edit).with_context(|| name.clone())?;
        eprintln!("{name}: {:?}", started.elapsed());
        ensure!(later.is_none(), "{name}: {later:?}");
        Ok(())
    };
    let share = |name: &str, read_only| SharedFolder {
        name: name.into(),
        path: host.join(name),
        read_only,
    };
    let access = |name: &str, read_only| Edit::UpdateShare {
        name: name.into(),
        path: None,
        read_only: Some(read_only),
    };
    for name in ["work", "second", "third"] {
        fs::create_dir(host.join(name))?;
        fs::write(host.join(name).join("file"), name)?;
    }
    let work = host.join("work");
    fs::write(work.join("go"), COMMANDS)?;
    fs::write(work.join("server.py"), SERVER)?;
    fs::write(work.join("writer"), WRITER)?;

    // This VM started without a folder and without a forward.
    now(Edit::AddShare(share("work", false)))?;
    start_script(tx, &work)?;
    let mut guest = Console {
        work: &work,
        commands: 0,
    };
    guest.run("setsid python3 server.py > /dev/null 2>&1 &\nuntil ss -Hlnu | grep :7001; do sleep 0.1; done")?;

    eprintln!("== Forwards");
    let tcp_host = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let udp_host = UdpSocket::bind("127.0.0.1:0")?.local_addr()?;
    let tcp = |guest: u16| -> Forward { format!("{}:{guest}", tcp_host.port()).parse().unwrap() };
    let udp =
        |guest: u16| -> Forward { format!("{}:{guest}/udp", udp_host.port()).parse().unwrap() };
    now(Edit::AddForward(tcp(7000)))?;
    now(Edit::AddForward(udp(7000)))?;
    let mut open = dial(tcp_host)?;
    ensure!(ask_tcp(&mut open, "a")? == "7000:a");
    ensure!(ask_udp(udp_host, b"b")? == b"7000:b");
    fs::write(work.join("intruder.py"), INTRUDER)?;
    let (stream, datagrams) = (
        TcpListener::bind("127.0.0.1:0")?,
        UdpSocket::bind("127.0.0.1:0")?,
    );
    let ports = [stream.local_addr()?.port(), datagrams.local_addr()?.port()];
    let result = guest.run(&format!("python3 intruder.py {} {}", ports[0], ports[1]))?;
    datagrams.set_nonblocking(true)?;
    let udp_arrived = datagrams.recv(&mut [0]).is_ok();
    eprintln!("127.0.0.1 from the guest: {result}, UDP arrived: {udp_arrived}");
    ensure!(result.ends_with("does not answer") && !udp_arrived);
    let large = [7; 1472];
    ensure!(ask_udp(udp_host, &large)? == large);
    now(Edit::Replace {
        forwards: vec![tcp(7001), udp(7001)],
        shares: vec![share("work", false)],
    })?;
    ensure!(ask_tcp(&mut dial(tcp_host)?, "c")? == "7001:c");
    ensure!(ask_udp(udp_host, b"d")? == b"7001:d");
    ensure!(ask_tcp(&mut open, "e")? == "7000:e", "lost a connection");
    now(Edit::RemoveForward(tcp(7001)))?;
    ensure!(dial(tcp_host).is_err());
    ensure!(ask_tcp(&mut open, "f")? == "7000:f", "lost a connection");

    eprintln!("== Folders");
    now(Edit::AddShare(share("second", true)))?;
    now(Edit::AddShare(share("third", false)))?;
    ensure!(guest.run("ls /mnt/shared")? == "second\nthird\nwork");
    ensure!(guest.run("cat /mnt/shared/second/file")? == "second");
    guest.run("! touch /mnt/shared/second/new")?;
    now(access("second", false))?;
    guest.run("touch /mnt/shared/second/new; rm /mnt/shared/second/new")?;
    let start = |guest: &mut Console, folder: &str, report: &str| -> Result<()> {
        guest.run(&format!(
            "setsid bash writer /mnt/shared/{folder}/log $PWD/{report} > /dev/null &"
        ))?;
        let log = host.join(folder).join("log");
        wait("the writer", 10, || log.exists())
    };
    let report = |name: &str, error: &str| {
        wait(error, 10, || {
            fs::read_to_string(work.join(name)).is_ok_and(|text| text.contains(error))
        })
    };
    start(&mut guest, "second", "read-only")?;
    now(access("second", true))?;
    report("read-only", "Read-only file system")?;
    now(access("second", false))?;
    start(&mut guest, "second", "removed")?;
    now(Edit::RemoveShare("second".into()))?;
    // Windows gets the folder back before the guest has noticed.
    fs::rename(host.join("second"), host.join("moved"))?;
    report("removed", "Stale file handle")?;
    ensure!(guest.run("ls /mnt/shared")? == "third\nwork");
    guest.run("! ls /mnt/shared/second")?;

    eprintln!("== Suspend and resume");
    start(&mut guest, "third", "resumed")?;
    tx.send(Input::Suspend)?;
    wait("the VM did not suspend", 60, || {
        suspended.load(Ordering::Acquire) == 1
    })?;
    ensure!(guest.run("ls /mnt/shared")? == "third\nwork");
    ensure!(ask_udp(udp_host, b"g")? == b"7001:g");
    let log = host.join("third").join("log");
    let before = fs::metadata(&log)?.len();
    wait("the open file", 10, || {
        fs::metadata(&log).is_ok_and(|log| log.len() > before)
    })?;
    now(Edit::AddForward(tcp(7000)))?;
    ensure!(ask_tcp(&mut dial(tcp_host)?, "h")? == "7000:h");
    now(Edit::RemoveShare("third".into()))?;
    report("resumed", "Stale file handle")?;
    now(Edit::AddShare(SharedFolder {
        name: "second".into(),
        path: host.join("moved"),
        read_only: true,
    }))?;
    ensure!(guest.run("cat /mnt/shared/second/file")? == "second");
    now(Edit::RemoveForward(udp(7001)))?;
    ensure!(ask_udp(udp_host, b"i").is_err());
    guest.run("! dmesg | grep -i -e 'virtiofs.*error' -e 'fuse.*error'")?;
    Ok(())
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_edit() -> Result<()> {
    supervised("tests::edits::live_edit", [2], 240, |dir, cpus| {
        let host = tempfile::tempdir_in(dir)?;
        let lib = Library::at(dir.join("library"))?;
        let iso = std::env::var_os("BLUEVM_TEST_ISO").context("BLUEVM_TEST_ISO")?;
        let vm = lib.create(
            "Edit".into(),
            iso.into(),
            None,
            false,
            Firmware::Direct,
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
        ARGS.set("systemd.unit=multi-user.target".into());
        let driven = drive_and_change_vm(
            &lib,
            vm.id,
            |tx, _, suspended, change| change_everything(host.path(), tx, suspended, change),
            unseen,
        );
        let log = fs::read_to_string(lib.dir(vm.id).join(LOG)).unwrap_or_default();
        driven.with_context(|| format!("Guest log follows\n{log}"))?;
        ensure!(!kernel_problem(&log), "Guest log follows\n{log}");
        Ok(())
    })
}
