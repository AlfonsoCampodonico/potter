//! `--allow-egress`: the private addresses a build's networked steps may reach, as exceptions to the
//! network policy (spec §9.5). They come from whoever runs potter, never from the project it builds.

use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};

pub use vmkit::net::Cidr;

/// Never opened: "this network", loopback, link-local (the cloud metadata service and the steps' own
/// DNS), multicast and reserved.
const NEVER: [(Ipv4Addr, u8); 4] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(224, 0, 0, 0), 3),
];

/// The networks `entries` open: each an IPv4 address, an IPv4 CIDR, or a fully qualified host name,
/// which stands for the addresses it has now.
pub fn parse_allow(entries: &[String]) -> Result<Vec<Cidr>, String> {
    parse_with(entries, |name| {
        // The final dot leaves out the search domains, which steps do not have.
        let found = (format!("{name}."), 0).to_socket_addrs().map_err(|e| e.to_string())?;
        Ok(found.map(|a| a.ip()).collect())
    })
}

fn parse_with(entries: &[String], lookup: impl Fn(&str) -> Result<Vec<IpAddr>, String>) -> Result<Vec<Cidr>, String> {
    let mut allow: Vec<Cidr> = Vec::new();
    for entry in entries {
        let fail = |why: String| format!("--allow-egress {entry:?}: {why}");
        let found = match entry.parse::<Cidr>() {
            Ok(c) if c.is_ipv6() => return Err(fail("steps have no IPv6".into())),
            Ok(c) => vec![c],
            Err(_) if !is_name(entry) => {
                return Err(fail(
                    "expected a host name, an IPv4 address or a CIDR, without a scheme, port or path".into(),
                ));
            }
            Err(_) => {
                let name = entry.trim_end_matches('.');
                let found: Vec<Cidr> = lookup(name)
                    .map_err(|e| fail(format!("looking up {name} (steps need the full name): {e}")))?
                    .into_iter()
                    .filter(IpAddr::is_ipv4)
                    .filter_map(|a| Cidr::new(a, 32))
                    .collect();
                if found.is_empty() {
                    return Err(fail("the name has no IPv4 address, and steps have no IPv6".into()));
                }
                found
            }
        };
        for c in found {
            if let Some((a, p)) = NEVER
                .iter()
                .find(|(a, p)| c.contains(IpAddr::V4(*a)) || Cidr::new(*a, *p).is_some_and(|n| n.contains(c.addr())))
            {
                return Err(fail(format!("{c} overlaps {a}/{p}, which steps can never reach")));
            }
            if !allow.contains(&c) {
                allow.push(c);
            }
        }
    }
    Ok(allow)
}

/// Whether `s` can be a host name. One whose last label is a number is a mistyped address.
fn is_name(s: &str) -> bool {
    let s = s.strip_suffix('.').unwrap_or(s);
    s.split('.')
        .all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        && !s
            .rsplit('.')
            .next()
            .is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(entries: &[&str]) -> Result<Vec<String>, String> {
        let entries: Vec<String> = entries.iter().map(|e| e.to_string()).collect();
        parse_with(&entries, |name| match name {
            "npm.tools.svc.cluster.local" => Ok(vec!["fd00::5".parse().unwrap(), "10.43.0.5".parse().unwrap()]),
            "six.example" => Ok(vec!["fd00::5".parse().unwrap()]),
            "metadata.example" => Ok(vec!["169.254.169.254".parse().unwrap()]),
            _ => Err("not found".into()),
        })
        .map(|a| a.iter().map(Cidr::to_string).collect())
    }

    #[test]
    fn addresses_networks_and_names_are_opened_once_each() {
        assert_eq!(parse(&[]).unwrap(), [""; 0]);
        assert_eq!(
            parse(&[
                "10.43.0.5",
                "npm.tools.svc.cluster.local",
                "npm.tools.svc.cluster.local.",
                "192.168.7.9/24"
            ])
            .unwrap(),
            ["10.43.0.5/32", "192.168.7.0/24"]
        );
    }

    #[test]
    fn what_no_step_may_reach_is_refused() {
        for e in [
            "169.254.169.254",
            "169.254.0.0/17",
            "127.0.0.1",
            "0.0.0.0/0",
            "128.0.0.0/1",
            "224.0.0.1",
            "metadata.example",
        ] {
            let why = parse(&[e]).unwrap_err();
            assert!(why.contains("can never reach") && why.contains(e), "{why}");
        }
    }

    #[test]
    fn what_cannot_work_is_refused() {
        for (e, want) in [
            ("https://npm.example", "without a scheme"),
            ("npm.example:4873", "without a scheme"),
            ("npm.example/npm", "without a scheme"),
            ("10.0.0.256", "without a scheme"),
            ("10.0.0.0/33", "without a scheme"),
            ("", "without a scheme"),
            ("fd00::5", "no IPv6"),
            ("six.example", "no IPv4"),
            ("npm.tools", "not found"),
        ] {
            let why = parse(&[e]).unwrap_err();
            assert!(why.contains(want), "{e}: {why}");
        }
    }
}
