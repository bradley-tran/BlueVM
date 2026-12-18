use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fmt, num::NonZeroU16, str::FromStr};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    #[default]
    Nat,
    Off,
}

impl fmt::Display for NetworkMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Nat => "NAT",
            Self::Off => "Off",
        })
    }
}

impl FromStr for NetworkMode {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "nat" => Ok(Self::Nat),
            "off" => Ok(Self::Off),
            _ => Err("expected nat or off"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forward {
    pub host: NonZeroU16,
    pub guest: NonZeroU16,
}

impl Forward {
    pub fn parse(host: &str, guest: &str) -> Result<Self> {
        Ok(Self {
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
        let (host, guest) = s
            .split_once(':')
            .context("expected HOST:GUEST, e.g. 2222:22")?;
        Self::parse(host, guest)
    }
}

impl fmt::Display for Forward {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "127.0.0.1:{} → guest TCP {}", self.host, self.guest)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Network {
    pub mode: NetworkMode,
    #[serde(default)]
    pub forwards: Vec<Forward>,
}

impl Network {
    // v0.1 had no adapter. Only explicitly created v0.2 VMs default to NAT.
    pub fn offline() -> Self {
        Self {
            mode: NetworkMode::Off,
            forwards: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        let mut hosts = HashSet::new();
        let mut guests = HashSet::new();
        for rule in &self.forwards {
            ensure!(
                hosts.insert(rule.host),
                "duplicate host TCP port {}",
                rule.host
            );
            ensure!(
                guests.insert(rule.guest),
                "duplicate guest TCP port {}",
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
    }
}
