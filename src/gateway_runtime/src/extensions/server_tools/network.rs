//! Validate the addresses actually handed to reqwest, not a separate DNS probe.
use crate::{Error, Result};
use std::{net::IpAddr, sync::Arc};
pub(super) fn check_ip(ip: IpAddr, private: bool) -> Result<()> {
    let ip = ip.to_canonical();
    let prohibited = match ip {
        IpAddr::V4(v) => {
            v.is_unspecified()
                || v.is_multicast()
                || v.is_broadcast()
                || v.is_link_local()
                || v.octets()[0] == 0
                || v.octets()[0] >= 240
        }
        IpAddr::V6(v) => v.is_unspecified() || v.is_multicast() || v.is_unicast_link_local(),
    };
    let local = match ip {
        IpAddr::V4(v) => {
            v.is_private()
                || v.is_loopback()
                || v.is_documentation()
                || v.octets()[0] == 100 && (64..128).contains(&v.octets()[1])
                || v.octets()[0] == 198 && (18..=19).contains(&v.octets()[1])
                || v.octets()[0] == 192
                    && (v.octets()[1] == 0 && v.octets()[2] == 0
                        || v.octets()[1] == 88 && v.octets()[2] == 99)
        }
        IpAddr::V6(v) => {
            v.is_loopback()
                || v.is_unique_local()
                || v.segments()[0] & 0xe000 != 0x2000
                || v.segments()[0] == 0x2002
                || v.segments()[0] == 0x3fff
                || v.segments()[0] == 0x2001
                    && (v.segments()[1] <= 0x01ff || v.segments()[1] == 0xdb8)
        }
    };
    if prohibited || local && !private {
        Err(Error::Config(
            "MCP destination address is not permitted".into(),
        ))
    } else {
        Ok(())
    }
}
pub(super) struct Resolver {
    private: bool,
}
impl reqwest::dns::Resolve for Resolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let private = self.private;
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if addresses.is_empty() || addresses.iter().any(|a| check_ip(a.ip(), private).is_err())
            {
                return Err(Box::<dyn std::error::Error + Send + Sync>::from(
                    "MCP DNS address is not permitted",
                ));
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}
pub(super) fn resolver(private: bool) -> Arc<Resolver> {
    Arc::new(Resolver { private })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blocks_metadata_and_mapped_loopback() {
        for s in [
            "127.0.0.1",
            "10.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "100.64.0.1",
        ] {
            assert!(check_ip(s.parse().unwrap(), false).is_err());
            assert!(check_ip(s.parse().unwrap(), true).is_ok());
        }
        for s in ["169.254.169.254", "fe80::1", "0.0.0.0", "224.0.0.1", "::"] {
            assert!(check_ip(s.parse().unwrap(), true).is_err());
        }
        assert!(check_ip("8.8.8.8".parse().unwrap(), false).is_ok());
    }
}
