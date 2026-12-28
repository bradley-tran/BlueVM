//! Networks between VMs. A network is only a name that several VMs have in
//! common, and each of them keeps an address in it.
use crate::{Library, Uuid, Vm};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, net::Ipv4Addr, ops::RangeInclusive};

/// The first three numbers of all addresses in the virtual network.
pub const SUBNET: [u8; 3] = [10, 0, 2];
/// The NAT itself, which each VM has for its own.
pub const GATEWAY: Ipv4Addr = address(1);
/// What a VM without a network gets.
pub const ALONE: Ipv4Addr = address(2);
/// Last numbers for members. The NAT uses some addresses from the top.
pub const MEMBERS: RangeInclusive<u8> = 10..=99;
/// Members have names in this domain, which is reserved for private use.
pub const DOMAIN: &str = "internal";
/// The longest part of a DNS name.
const MAX_LABEL: usize = 63;

const fn address(last: u8) -> Ipv4Addr {
    let [a, b, c] = SUBNET;
    Ipv4Addr::new(a, b, c, last)
}

/// The network that a VM is in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Joined {
    pub name: String,
    /// The library fills this in when it saves the VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<Ipv4Addr>,
}

impl Joined {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            address: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        validate_network_name(&self.name)?;
        ensure!(
            self.address
                .is_none_or(|a| a.octets()[..3] == SUBNET && MEMBERS.contains(&a.octets()[3])),
            "invalid address in the network {}",
            self.name
        );
        Ok(())
    }

    pub(crate) fn is(&self, name: &str) -> bool {
        same(&self.name, name)
    }
}

/// Whether two names stand for the same network.
fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

pub fn validate_network_name(name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "Enter a name for the network.");
    ensure!(
        name.len() <= 64,
        "Choose a shorter name for the network (up to 64 bytes)."
    );
    ensure!(
        name.trim() == name && !name.chars().any(char::is_control) && !name.starts_with('-'),
        "Avoid leading dashes, surrounding spaces and control characters in the name of the network."
    );
    Ok(())
}

/// The hardware address of a VM's network adapter.
pub fn mac(id: Uuid) -> [u8; 6] {
    let mut mac = [0x02; 6];
    mac[1..].copy_from_slice(&id.as_bytes()[..5]);
    mac
}

/// A VM in a network, whether it runs or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Member {
    pub id: Uuid,
    /// The name of the VM.
    pub name: String,
    /// The first part of its name for the other guests.
    pub host: String,
    pub address: Ipv4Addr,
}

/// The name of a VM in the form that DNS allows.
fn label(name: &str) -> String {
    let mut label = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            label.push(c.to_ascii_lowercase());
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
    }
    label.truncate(MAX_LABEL);
    label.trim_end_matches('-').to_owned()
}

/// Give each VM a name that no other has. The lowest address comes first.
fn name_hosts(members: &mut [Member]) {
    members.sort_by_key(|m| (m.address, m.id));
    let mut taken = HashSet::new();
    for member in members {
        let own = format!("vm-{}", member.address.octets()[3]);
        let wanted = label(&member.name);
        // This form belongs to the VM with that address.
        let reserved = wanted
            .strip_prefix("vm-")
            .is_some_and(|n| n.parse::<u8>().is_ok())
            && wanted != own;
        member.host = match wanted.is_empty() || reserved || taken.contains(&wanted) {
            true => own,
            false => wanted,
        };
        taken.insert(member.host.clone());
    }
}

impl Vm {
    /// Every network and address that belongs to this VM, also from the time of
    /// its snapshots.
    fn memberships(&self) -> impl Iterator<Item = &Joined> {
        let saved = self.snapshots().iter().filter_map(|s| s.memory.as_ref());
        self.network
            .joined
            .iter()
            .chain(saved.filter_map(|memory| memory.joined.as_ref()))
    }

    /// Whether a version of BlueVM without networks would start this VM, or one
    /// of its snapshots, with other access than it should have.
    pub(crate) fn uses_networks(&self) -> bool {
        self.memberships().next().is_some()
    }
}

/// All VMs in a network, by address, without those whose adapter is off.
pub fn members<'a>(vms: impl IntoIterator<Item = &'a Vm>, network: &str) -> Vec<Member> {
    let member = |vm: &Vm| {
        let joined = vm.network.active().filter(|joined| joined.is(network))?;
        Some(Member {
            id: vm.id,
            name: vm.name.clone(),
            host: String::new(),
            address: joined.address?,
        })
    };
    let mut members: Vec<_> = vms.into_iter().filter_map(member).collect();
    name_hosts(&mut members);
    members
}

/// The names of all networks, for suggestions.
pub fn networks<'a>(vms: impl IntoIterator<Item = &'a Vm>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for joined in vms.into_iter().filter_map(|vm| vm.network.joined.as_ref()) {
        if !names.iter().any(|name| joined.is(name)) {
            names.push(joined.name.clone());
        }
    }
    names.sort_by_key(|name| name.to_lowercase());
    names
}

impl Member {
    /// What the other guests call this VM.
    pub fn hostname(&self) -> String {
        format!("{}.{DOMAIN}", self.host)
    }
}

impl Library {
    pub fn members(&self, network: &str) -> Result<Vec<Member>> {
        Ok(members(&self.list()?.vms, network))
    }

    /// Give a VM an address that nobody else in its network has. It keeps the
    /// one that it had before if it can. Hold `inventory.lock` until the VM is
    /// saved.
    pub(crate) fn assign_address(&self, vm: &mut Vm, before: Option<&Vm>) -> Result<()> {
        let Some(joined) = &vm.network.joined else {
            return Ok(());
        };
        joined.validate()?;
        let vms = self.list()?.vms;
        let in_network = |vm: &Vm| -> Vec<Ipv4Addr> {
            vm.memberships()
                .filter(|other| other.is(&joined.name))
                .filter_map(|other| other.address)
                .collect()
        };
        let taken: HashSet<_> = vms
            .iter()
            .filter(|other| other.id != vm.id)
            .flat_map(in_network)
            .collect();
        let before = before.and_then(|vm| vm.network.joined.as_ref());
        let before = before.filter(|before| before.is(&joined.name));
        let free = joined
            .address
            .into_iter()
            .chain(before.and_then(|before| before.address))
            .chain(in_network(vm))
            .chain(MEMBERS.map(address))
            .find(|address| !taken.contains(address))
            .with_context(|| format!("the network {} has no address left", joined.name))?;
        if let Some(joined) = &mut vm.network.joined {
            joined.address = Some(free);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CloneOptions, Edit, Join, Network, NetworkMode, tests::sample};
    use std::ops::ControlFlow::Continue;

    fn library() -> Result<(tempfile::TempDir, Library)> {
        let root = tempfile::tempdir()?;
        let lib = Library::at(root.path().join("VMs"))?;
        Ok((root, lib))
    }

    fn vm(name: &str, network: Option<&str>) -> Vm {
        let mut vm = sample();
        vm.name = name.into();
        vm.disk_gib = 16;
        vm.installed = true;
        vm.network.joined = network.map(Joined::new);
        vm.version = vm.needed_version();
        vm
    }

    fn last(vm: &Vm) -> Option<u8> {
        Some(vm.network.joined.as_ref()?.address?.octets()[3])
    }

    fn join(mode: NetworkMode, name: &str) -> Edit {
        Edit::Network {
            mode,
            forwards: None,
            joined: Join::Network(name.into()),
        }
    }

    #[test]
    fn members_get_and_keep_their_own_addresses() -> Result<()> {
        let (_root, lib) = library()?;
        let add = |name: &str, network| lib.insert(vm(name, network));
        let [web, db] = [add("Web", Some("lab"))?, add("db", Some("Lab"))?];
        assert_eq!((last(&web), last(&db)), (Some(10), Some(11)));
        // Another network starts from the beginning.
        let other = add("Other", Some("test"))?;
        let alone = add("Alone", None)?;
        assert_eq!((last(&other), last(&alone)), (Some(10), None));
        assert_eq!((web.version, alone.version), (7, 1));
        let hosts = |network: &str| -> Result<Vec<(String, u8)>> {
            let members = lib.members(network)?.into_iter();
            Ok(members.map(|m| (m.host, m.address.octets()[3])).collect())
        };
        assert_eq!(hosts("LAB")?, [("web".into(), 10), ("db".into(), 11)]);
        assert_eq!(networks(&lib.list()?.vms), ["Lab", "test"]);

        // The same network again changes nothing, and moving away frees the
        // address for others.
        let same = lib.apply(db.id, join(NetworkMode::Private, "lab"))?;
        assert_eq!(
            (last(&same), same.network.mode),
            (Some(11), NetworkMode::Private)
        );
        assert_eq!(
            last(&lib.apply(web.id, join(NetworkMode::Nat, "test"))?),
            Some(11)
        );
        assert_eq!(last(&add("New", Some("lab"))?), Some(10));
        assert_eq!(
            last(&lib.apply(web.id, join(NetworkMode::Nat, "lab"))?),
            Some(12)
        );

        // An adapter that is off keeps its place, but nobody can reach it.
        let mode = |mode, joined| Edit::Network {
            mode,
            forwards: None,
            joined,
        };
        lib.apply(web.id, mode(NetworkMode::Off, Join::Keep))?;
        assert_eq!(hosts("lab")?.len(), 2);
        assert_eq!(last(&add("Next", Some("lab"))?), Some(13));
        // Private needs a network.
        for joined in [Join::Leave, Join::Network(" ".into())] {
            assert!(
                lib.apply(db.id, mode(NetworkMode::Private, joined))
                    .is_err()
            );
        }
        let left = lib.apply(db.id, mode(NetworkMode::Nat, Join::Leave))?;
        assert_eq!((left.network, left.version), (Network::default(), 1));
        Ok(())
    }

    #[test]
    fn a_network_can_be_full() -> Result<()> {
        let (_root, lib) = library()?;
        for n in MEMBERS {
            assert_eq!(last(&lib.insert(vm(&n.to_string(), Some("lab")))?), Some(n));
        }
        let error = lib.insert(vm("more", Some("lab"))).unwrap_err();
        assert!(error.to_string().contains("no address left"), "{error}");
        lib.insert(vm("more", Some("other")))?;
        Ok(())
    }

    #[test]
    fn vms_that_join_at_the_same_time_do_not_share_an_address() -> Result<()> {
        let (_root, lib) = library()?;
        let vms: Vec<_> = (0..8)
            .map(|n| lib.insert(vm(&format!("VM {n}"), None)))
            .collect::<Result<_>>()?;
        std::thread::scope(|scope| {
            for vm in &vms {
                scope.spawn(|| lib.apply(vm.id, join(NetworkMode::Nat, "lab")).unwrap());
            }
        });
        let members = lib.members("lab")?;
        let addresses: HashSet<_> = members.iter().map(|m| m.address).collect();
        assert_eq!(addresses, MEMBERS.take(8).map(address).collect());
        Ok(())
    }

    #[test]
    fn copies_and_snapshots_do_not_take_an_address_twice() -> Result<()> {
        let (root, lib) = library()?;
        let web = lib.insert(vm("Web", Some("lab")))?;
        let clone = |name: &str, join: Join| {
            let options = CloneOptions {
                name: name.into(),
                join,
                ..Default::default()
            };
            lib.clone_vm(web.id, options, |_| Continue(()))
        };
        let copy = clone("Copy", Join::Keep)?;
        assert_eq!(last(&copy), Some(11));
        assert_eq!(lib.get(copy.id)?.network, copy.network);
        assert_eq!(
            last(&clone("Far", Join::Network("other".into()))?),
            Some(10)
        );

        assert_eq!(last(&clone("Alone", Join::Leave)?), None);

        // The guest in the snapshot still has this address.
        let mut lease = lib.acquire(web.id)?;
        std::fs::write(lease.new_state_file()?, "state")?;
        lease.publish_state()?;
        lease.set_suspended(5)?;
        drop(lease);
        let snapshot = lib.create_snapshot(web.id, "memory".into())?;
        lib.discard_state(web.id)?;
        let leave = Edit::Network {
            mode: NetworkMode::Nat,
            forwards: None,
            joined: Join::Leave,
        };
        let left = lib.apply(web.id, leave)?;
        assert_eq!((last(&left), left.version), (None, 7));
        assert_eq!(
            left.restored_settings(&snapshot),
            ["VM network: none → lab (10.0.2.10)"]
        );
        assert_eq!(last(&lib.insert(vm("New", Some("lab")))?), Some(12));
        lib.restore_snapshot(web.id, snapshot.id, false)?;
        assert_eq!(last(&lib.get(web.id)?), Some(10));
        lib.discard_state(web.id)?;

        // An import keeps the address only if it is free.
        let file = root.path().join("web.bluevm");
        lib.export(web.id, &file, None, false, |_| Continue(()))?;
        let import = |name: &str| -> Result<Vm> {
            let file = crate::ExportFile::open(&file)?;
            lib.import(file, None, Some(name.into()), |_| Continue(()))
        };
        assert_eq!(last(&import("Second")?), Some(13));
        lib.delete(web.id)?;
        let back = import("Back")?;
        assert_eq!((back.id, last(&back)), (web.id, Some(10)));
        Ok(())
    }

    #[test]
    fn guests_have_names_that_dns_allows() {
        let hosts = |names: &[&str]| -> Vec<String> {
            let mut members: Vec<_> = (10..)
                .zip(names)
                .map(|(last, name)| Member {
                    id: Uuid::new_v4(),
                    name: (*name).into(),
                    host: String::new(),
                    address: address(last),
                })
                .collect();
            name_hosts(&mut members);
            members.into_iter().map(|m| m.host).collect()
        };
        let names = [
            "Web Server",
            " --Web.server!",
            "日本",
            "vm-10",
            "vm-14",
            "VM-300",
        ];
        let expected = ["web-server", "vm-11", "vm-12", "vm-13", "vm-14", "vm-300"];
        assert_eq!(hosts(&names), expected);
        let long = hosts(&["a".repeat(64).as_str(), &format!("{} b", "a".repeat(62))]);
        assert_eq!(long, ["a".repeat(63), "a".repeat(62)]);
    }

    #[test]
    fn invalid_networks_are_refused() {
        let check = |change: &dyn Fn(&mut Network)| {
            let mut network = vm("Web", Some("lab")).network;
            change(&mut network);
            network.validate()
        };
        assert!(check(&|_| ()).is_ok());
        assert!(check(&|n| n.mode = NetworkMode::Private).is_ok());
        assert!(check(&|n| (n.mode, n.joined) = (NetworkMode::Private, None)).is_err());
        for name in ["", " lab", "-lab", "a\nb", &"x".repeat(65)] {
            assert!(
                check(&|n| n.joined = Some(Joined::new(name))).is_err(),
                "{name}"
            );
        }
        for bad in [
            [10, 0, 2, 1],
            [10, 0, 2, 2],
            [10, 0, 2, 100],
            [10, 0, 3, 10],
        ] {
            let set = |n: &mut Network| n.joined.as_mut().unwrap().address = Some(bad.into());
            assert!(check(&set).is_err());
        }
    }
}
