//! An installed VM whose disk grows, with and without snapshots.
use super::{
    suspend::{drive_vm, wait},
    *,
};
use bluevm_core::{CloneOptions, Library, SharedFolder, Uuid};
use std::ops::ControlFlow;

/// Runs as root while the installed guest starts, and powers it off.
const CHECKS: &str = r#"
cd /mnt/shared/work
trap 'dmesg > dmesg; touch finished; systemctl poweroff' EXIT
exec > output 2>&1
set -ex
export LC_ALL=C
timeout 90 systemctl is-system-running --wait || systemctl --failed --no-pager
root=$(findmnt -no SOURCE / | sed 's/\[.*//')
lsblk -o NAME,START,SIZE,FSTYPE,MOUNTPOINTS /dev/vda
systemctl status --no-pager systemd-growfs-root.service || true

# The partitions reach the end of the disk and the root fills its own.
[ $(blockdev --getsz /dev/vda) = $(cat sectors) ]
end=0
for part in /sys/block/vda/vda?*; do
    last=$(($(cat $part/start) + $(cat $part/size)))
    [ $last -le $end ] || end=$last
done
[ $end -ge $(($(cat sectors) - 4096)) ]
if command -v sfdisk; then
    sfdisk --verify /dev/vda
else
    parted -ms /dev/vda unit s print
fi
! dmesg | grep GPT:
size=$(df -B1 --output=size / | tail -1)
[ $size -ge $(($(blockdev --getsize64 $root) / 100 * 95)) ]
for id in $(sed -n 's/^UUID=\([^ \t]*\)[ \t].*[ \t]swap[ \t].*/\1/p' /etc/fstab); do
    swapon --noheadings --show=UUID | grep $id
done
systemctl is-enabled fstrim.timer

if [ -e reclaim ]; then
    systemctl is-active qemu-guest-agent || (apt-get update && apt-get install -y qemu-guest-agent) > /dev/null
    systemctl start qemu-guest-agent
    head -c 1G /dev/urandom > /var/tmp/bluevm-test
    sync
    rm /var/tmp/bluevm-test
    sync
    touch deleted
    until [ -e reclaimed ]; do sleep 1; done
fi
echo passed
"#;

fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for part in data.chunks(3) {
        let bits =
            part.iter().fold(0, |bits, &b| bits << 8 | u32::from(b)) << (8 * (3 - part.len()));
        for i in 0..4 {
            let digit = DIGITS[(bits >> (18 - 6 * i)) as usize & 63] as char;
            out.push(if i <= part.len() { digit } else { '=' });
        }
    }
    out
}

/// Kernel arguments that run `go` from the shared folder as root.
pub(super) fn unit_args() -> String {
    let unit = base64(
        b"[Unit]\nRequires=mnt-shared.mount\nAfter=mnt-shared.mount\n[Service]\nExecStart=/bin/sh /mnt/shared/work/go\n",
    );
    format!(
        "systemd.set_credential_binary=systemd.extra-unit.bluevm-test.service:{unit} systemd.wants=bluevm-test.service"
    )
}

/// Start the VM and let the guest check itself.
fn check(lib: &Library, id: Uuid, dir: &Path, args: &str, reclaim: bool) -> Result<()> {
    let vm = lib.get(id)?;
    let work = tempfile::tempdir_in(dir)?;
    let file = |name: &str| work.path().join(name);
    std::fs::write(file("go"), CHECKS)?;
    std::fs::write(file("sectors"), (u64::from(vm.disk_gib) << 21).to_string())?;
    if reclaim {
        std::fs::write(file("reclaim"), [])?;
    }
    if vm.shares.iter().any(|share| share.name == "work") {
        lib.remove_share(id, "work")?;
    }
    lib.add_share(
        id,
        SharedFolder {
            name: "work".into(),
            path: work.path().into(),
            read_only: false,
        },
    )?;
    ARGS.set(format!("{} {args}", unit_args()));
    let result = drive_vm(lib, id, |tx, display, _| {
        if reclaim {
            wait("the deleted file", 180, || {
                file("deleted").exists() || file("finished").exists()
            })?;
            let before = lib.disk_usage(id)?;
            *display.reclaim.lock().unwrap() = Reclaim::Running;
            tx.send(Input::Reclaim)?;
            let state = || display.reclaim.lock().unwrap().clone();
            wait("the guest agent", 60, || state() != Reclaim::Running)?;
            std::fs::write(file("reclaimed"), [])?;
            let after = lib.disk_usage(id)?;
            eprintln!("Host size {} MiB, then {} MiB", before >> 20, after >> 20);
            ensure!(state() == Reclaim::Done, "{:?}", state());
            ensure!(after + (900 << 20) < before, "the host got no space back");
        }
        wait("the checks", 180, || file("finished").exists())?;
        wait("the guest's power-off", 60, || !lib.busy(id))
    });
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let output = read(file("output"));
    let context = || {
        let log = read(lib.dir(id).join(LOG));
        let note = read(lib.dir(id).join(ERROR));
        let log = log.lines().rev().take(60).collect::<Vec<_>>();
        let log = log.into_iter().rev().collect::<Vec<_>>().join("\n");
        format!("{note}\nGuest output follows\n{output}\n{log}")
    };
    result.with_context(context)?;
    ensure!(output.lines().any(|line| line == "passed"), context());
    ensure!(!lib.dir(id).join(ERROR).exists(), context());
    eprintln!("{output}");
    Ok(())
}

/// Changes the VM in `BLUEVM_TEST_VM`, which has to be a copy.
#[test]
#[ignore = "requires WHP and BLUEVM_TEST_VM"]
fn installed_growth() -> Result<()> {
    supervised("tests::growth::installed_growth", [4], 900, |dir, cpus| {
        let path =
            std::path::PathBuf::from(std::env::var_os("BLUEVM_TEST_VM").context("BLUEVM_TEST_VM")?);
        let lib = Library::at(path.parent().context("no library")?.into())?;
        let id = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("no VM")?
            .parse()?;
        let grow =
            |id, gib| lib.set_resources(id, Some(cpus), None, None, None, None, None, Some(gib));
        let expand = |id| -> Result<bool> { Ok(lib.get(id)?.expand) };
        let gib = lib.get(id)?.disk_gib;
        let name = || format!("growth {gib} {}", std::process::id());

        eprintln!("== The disk as it is");
        ensure!(grow(id, gib + 4)?.expand);
        check(&lib, id, dir, "", true)?;
        // The next start notices that nothing is left to do.
        ensure!(expand(id)?);
        check(&lib, id, dir, "fsck.mode=force", false)?;
        ensure!(!expand(id)?);

        eprintln!("== Above a snapshot");
        let snapshot = lib.create_snapshot(id, name())?.id;
        ensure!(grow(id, gib + 12)?.expand);
        check(&lib, id, dir, "", true)?;

        eprintln!("== The snapshot from before, on the larger disk");
        lib.restore_snapshot(id, snapshot, false)?;
        ensure!(expand(id)? && lib.get(id)?.disk_gib == gib + 12);
        check(&lib, id, dir, "", false)?;

        eprintln!("== A clone of that snapshot");
        let options = CloneOptions {
            name: name(),
            snapshot: Some(snapshot),
            cpus: None,
            memory_mib: None,
            display: None,
            resolution: None,
            audio: None,
            clipboard: None,
            network: None,
        };
        let clone = lib.clone_vm(id, options, |_| ControlFlow::Continue(()))?;
        ensure!(clone.expand && clone.disk_gib == gib + 12);
        check(&lib, clone.id, dir, "", false)?;
        lib.delete(clone.id)
    })
}
