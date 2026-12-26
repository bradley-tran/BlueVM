use crate::Joined;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fmt, num::NonZeroU16, str::FromStr};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    #[default]
    Nat,
    /// Only the other VMs of its network, and forwards from Windows.
    Private,
    Off,
}

impl NetworkMode {
    pub const ALL: [Self; 3] = [Self::Nat, Self::Private, Self::Off];
}

impl fmt::Display for NetworkMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Nat => "NAT",
            Self::Private => "Private",
            Self::Off => "Off",
        })
    }
}

impl FromStr for NetworkMode {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "nat" => Ok(Self::Nat),
            "private" => Ok(Self::Private),
            "off" => Ok(Self::Off),
            _ => Err("expected nat, private or off"),
        }
    }
}

pub const PRIVATE_NEEDS_NETWORK: &str =
    "A private VM only reaches the VMs in its network. Enter the name of a network.";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Tcp,
    Udp,
}

impl Protocol {
    pub const ALL: [Self; 2] = [Self::Tcp, Self::Udp];
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forward {
    pub protocol: Protocol,
    pub host: NonZeroU16,
    pub guest: NonZeroU16,
}

impl Forward {
    pub fn parse(protocol: Protocol, host: &str, guest: &str) -> Result<Self> {
        Ok(Self {
            protocol,
            host: host.parse().context("enter a host port from 1 to 65535")?,
            guest: guest
                .parse()
                .context("enter a guest port from 1 to 65535")?,
        })
    }
}

impl FromStr for Forward {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let (ports, protocol) = match s.split_once('/') {
            None => (s, Protocol::Tcp),
            Some((ports, "tcp")) => (ports, Protocol::Tcp),
            Some((ports, "udp")) => (ports, Protocol::Udp),
            Some(_) => bail!("expected /tcp or /udp after the ports"),
        };
        let (host, guest) = ports
            .split_once(':')
            .context("expected HOST:GUEST, e.g. 2222:22 or 5353:53/udp")?;
        Self::parse(protocol, host, guest)
    }
}

impl fmt::Display for Forward {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "127.0.0.1:{} → guest {} {}",
            self.host, self.protocol, self.guest
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Saved", into = "Saved")]
pub struct Network {
    pub mode: NetworkMode,
    pub forwards: Vec<Forward>,
    /// The network that the VM shares with others. It stays while the adapter
    /// is off, like the forwards.
    pub joined: Option<Joined>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Ports {
    host: NonZeroU16,
    guest: NonZeroU16,
}

/// v0.17 and older ignore the second list. With a protocol in the first one,
/// they would open a UDP forward as TCP.
#[derive(Serialize, Deserialize)]
struct Saved {
    mode: NetworkMode,
    #[serde(default)]
    forwards: Vec<Ports>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    udp_forwards: Vec<Ports>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    joined: Option<Joined>,
}

impl From<Saved> for Network {
    fn from(saved: Saved) -> Self {
        let rules = |protocol, ports: Vec<Ports>| {
            ports.into_iter().map(move |p| Forward {
                protocol,
                host: p.host,
                guest: p.guest,
            })
        };
        Self {
            mode: saved.mode,
            forwards: rules(Protocol::Tcp, saved.forwards)
                .chain(rules(Protocol::Udp, saved.udp_forwards))
                .collect(),
            joined: saved.joined,
        }
    }
}

impl From<Network> for Saved {
    fn from(network: Network) -> Self {
        let ports = |protocol| {
            let rules = network.forwards.iter().filter(|f| f.protocol == protocol);
            rules
                .map(|f| Ports {
                    host: f.host,
                    guest: f.guest,
                })
                .collect()
        };
        Self {
            mode: network.mode,
            forwards: ports(Protocol::Tcp),
            udp_forwards: ports(Protocol::Udp),
            joined: network.joined,
        }
    }
}

impl Network {
    // v0.1 had no adapter. Only explicitly created v0.2 VMs default to NAT.
    pub fn offline() -> Self {
        Self {
            mode: NetworkMode::Off,
            ..Self::default()
        }
    }

    /// The network that the guest can reach now.
    pub fn active(&self) -> Option<&Joined> {
        let on = self.mode != NetworkMode::Off;
        self.joined.as_ref().filter(|_| on)
    }

    pub fn validate(&self) -> Result<()> {
        match &self.joined {
            Some(joined) => joined.validate()?,
            None => ensure!(self.mode != NetworkMode::Private, PRIVATE_NEEDS_NETWORK),
        }
        let mut hosts = HashSet::new();
        let mut guests = HashSet::new();
        for rule in &self.forwards {
            let protocol = rule.protocol;
            ensure!(
                hosts.insert((protocol, rule.host)),
                "duplicate host {protocol} port {}",
                rule.host
            );
            ensure!(
                guests.insert((protocol, rule.guest)),
                "duplicate guest {protocol} port {}",
                rule.guest
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ports_and_unique_endpoints() {
        for bad in [
            "0:1",
            "1:0",
            "1",
            "1:65536",
            "-1:2",
            "1:2:3",
            "localhost:22",
            "1:2/",
            "1:2/sctp",
            "1:2/udp/tcp",
            "1:2/tcp/tcp",
        ] {
            assert!(bad.parse::<Forward>().is_err());
        }
        let mut network = Network::default();
        network.forwards.push("1:65535".parse().unwrap());
        for duplicate in ["1:22", "2222:65535"] {
            network.forwards.push(duplicate.parse().unwrap());
            assert!(network.validate().is_err());
            network.forwards.pop();
        }
        network.forwards.push("2222:22".parse().unwrap());
        assert!(network.validate().is_ok());
        // Ports are separate for each protocol.
        network.forwards.push("2222:22/udp".parse().unwrap());
        assert!(network.validate().is_ok());
        network.forwards.push("2222:23/udp".parse().unwrap());
        let error = network.validate().unwrap_err().to_string();
        assert_eq!(error, "duplicate host UDP port 2222");
    }

    #[test]
    fn older_versions_see_only_tcp_forwards() {
        let old = serde_json::json!({"mode": "nat", "forwards": [{"host": 2222, "guest": 22}]});
        let mut network: Network = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(network.forwards, ["2222:22/tcp".parse().unwrap()]);
        assert_eq!(serde_json::to_value(&network).unwrap(), old);

        network.forwards.push("5353:53/udp".parse().unwrap());
        let saved = serde_json::to_value(&network).unwrap();
        assert_eq!(saved["forwards"], old["forwards"]);
        let udp = serde_json::json!([{"host": 5353, "guest": 53}]);
        assert_eq!(saved["udp_forwards"], udp);
        assert_eq!(serde_json::from_value::<Network>(saved).unwrap(), network);
        assert_eq!(
            network.forwards[1].to_string(),
            "127.0.0.1:5353 → guest UDP 53"
        );
    }
}
