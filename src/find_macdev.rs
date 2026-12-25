//! Find the Mac behind `macdev` and `lima-dev` by its SSH host key, and connect to it.
//!
//! The Mac changes address and network: mDNS does not cross subnets, and the Mac sometimes sits on a subnet upstream of
//! the laptop's router. A host counts as the Mac only when its ed25519 host key equals the `lima-dev` key in `known_hosts`.
//! Candidates, in order: the last address that worked, the mDNS name, every address in the history file, then every host
//! of each local subnet and of each subnet in the history. The history file holds one address per line, newest first.
use crate::process::{Outcome, fail};
use rustix::fs::{FlockOperation, flock};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The Mac's native macOS sshd: its `known_hosts` name (`HostKeyAlias`), and the `Host` whose `HostName` in the ssh config is its mDNS name.
const ALIAS: &str = "lima-dev";
const SCAN_WORKERS: usize = 64;
const KEYSCAN_SECONDS: &str = "2";

/// The /24 around `address`, by its first host number.
fn subnet(address: Ipv4Addr) -> u32 {
    u32::from(address) & 0xffff_ff00
}

/// The base64 ed25519 key in `ssh-keyscan` or `ssh-keygen -F` output.
fn key_of(output: &str) -> Option<String> {
    output.lines().filter(|line| !line.starts_with('#')).find_map(|line| {
        line.split_whitespace().skip_while(|field| *field != "ssh-ed25519").nth(1).map(str::to_owned)
    })
}

/// The stdout of `program`, empty when it cannot run: every candidate source may fail.
fn output(program: &str, arguments: &[&str]) -> String {
    Command::new(program).args(arguments).output().map_or_default(|done| String::from_utf8_lossy(&done.stdout).into_owned())
}

/// The ed25519 key that the host at `address` presents, or None when nothing answers.
fn keyscan(address: Ipv4Addr) -> Option<String> {
    key_of(&output("ssh-keyscan", &["-T", KEYSCAN_SECONDS, "-t", "ed25519", &address.to_string()]))
}

fn local_subnets() -> Vec<u32> {
    let listing = output("ip", &["-4", "-o", "addr"]);
    let addresses = listing.lines().filter_map(|line| line.split_whitespace().nth(3)?.split('/').next()?.parse::<Ipv4Addr>().ok());
    addresses.filter(|address| !address.is_loopback()).map(subnet).collect()
}

/// The `HostName` in `ssh -G` output.
fn host_name(settings: &str) -> Option<&str> {
    settings.lines().find_map(|line| line.strip_prefix("hostname "))
}

/// The address of the name that the ssh config gives the Mac.
fn mdns_address() -> Option<Ipv4Addr> {
    output("getent", &["ahostsv4", host_name(&output("timeout", &["5", "ssh", "-G", ALIAS]))?]).split_whitespace().next()?.parse().ok()
}

/// Every address probed one by one, and each subnet scanned.
#[derive(Debug, PartialEq)]
struct NotFound {
    probed: Vec<Ipv4Addr>,
    subnets: Vec<u32>,
}

/// The first host that `is_mac` accepts: the last address, the mDNS name and the rest of the history, then a parallel
/// scan of every subnet, which stops at the first hit.
fn find(
    is_mac: impl Fn(Ipv4Addr) -> bool + Sync, recent: &[Ipv4Addr], resolve: impl Fn() -> Option<Ipv4Addr>, local: &[u32],
) -> Result<Ipv4Addr, NotFound> {
    let mut probed = Vec::new();
    let mut quick = |address: Ipv4Addr| {
        let new = !probed.contains(&address);
        if new {
            probed.push(address);
        }
        new && is_mac(address)
    };
    if let Some(&last) = recent.first() && quick(last) {
        return Ok(last);
    }
    if let Some(named) = resolve() && quick(named) {
        return Ok(named);
    }
    if let Some(&old) = recent.iter().find(|address| quick(**address)) {
        return Ok(old);
    }
    let mut subnets: Vec<u32> = Vec::new();
    for net in local.iter().copied().chain(recent.iter().copied().map(subnet)) {
        if !subnets.contains(&net) {
            subnets.push(net);
        }
    }
    let hosts: Vec<Ipv4Addr> =
        subnets.iter().flat_map(|net| (1..255).map(move |host| Ipv4Addr::from(net + host))).filter(|host| !probed.contains(host)).collect();
    let (next, found) = (AtomicUsize::new(0), Mutex::new(None));
    std::thread::scope(|scope| {
        for _ in 0..SCAN_WORKERS.min(hosts.len()) {
            scope.spawn(|| {
                while let Some(&host) = hosts.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if is_mac(host) {
                        next.store(hosts.len(), Ordering::Relaxed);
                        found.lock().expect("no scan panics").get_or_insert(host);
                    }
                }
            });
        }
    });
    found.into_inner().expect("no scan panics").ok_or(NotFound { probed, subnets })
}

fn history_file() -> Outcome<PathBuf> {
    let home = std::env::home_dir().ok_or_else(|| fail(1, "find-macdev: no home directory"))?;
    Ok(home.join(".local/state/macdev/addresses"))
}

fn read_history(path: &Path) -> io::Result<Vec<Ipv4Addr>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text.split_whitespace().filter_map(|word| word.parse().ok()).collect()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Merge `address` with the latest history and publish the complete list atomically.
fn remember(path: &Path, address: Ipv4Addr) -> io::Result<()> {
    let directory = path.parent().expect("the history file has a folder");
    fs::create_dir_all(directory)?;
    let lock = OpenOptions::new().append(true).create(true).open(path.with_extension("lock"))?;
    flock(&lock, FlockOperation::LockExclusive)?;
    let recent = read_history(path)?;
    if recent.first() == Some(&address) {
        return Ok(());
    }
    let mut updated = tempfile::NamedTempFile::new_in(directory)?;
    for address in std::iter::once(address).chain(recent.into_iter().filter(|old| *old != address)) {
        writeln!(updated, "{address}")?;
    }
    updated.persist(path).map_err(|failure| failure.error)?;
    Ok(())
}

pub fn main(connect: Option<u16>) -> Outcome {
    let expected = key_of(&output("ssh-keygen", &["-F", ALIAS]))
        .ok_or_else(|| fail(1, format!("find-macdev: known_hosts has no ed25519 key for {ALIAS}")))?;
    let file = history_file()?;
    let recent = read_history(&file)?;
    let mac = find(|address| keyscan(address).as_ref() == Some(&expected), &recent, mdns_address, &local_subnets()).map_err(|missing| {
        let subnets: Vec<String> = missing.subnets.iter().map(|net| format!("{}/24", Ipv4Addr::from(*net))).collect();
        fail(1, format!(
            "find-macdev: no host with the {ALIAS} key. Probed {:?}; scanned {subnets:?}. The Mac is asleep, off the network, \
             or on a subnet that is in neither list: add one of its addresses to {}.", missing.probed, file.display()
        ))
    })?;
    remember(&file, mac)?;
    if let Some(port) = connect {
        return Err(fail(127, format!("find-macdev: nc: {}", Command::new("nc").args([mac.to_string(), port.to_string()]).exec())));
    }
    println!("{mac}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().unwrap()
    }

    #[test]
    fn a_key_is_read_from_both_tools_and_never_from_a_comment() {
        assert_eq!(key_of("# host ssh-ed25519 NO\nhost ssh-ed25519 KEY comment\n").as_deref(), Some("KEY"));
        assert_eq!(key_of("host ssh-rsa KEY\nhost ssh-ed25519\n"), None);
    }

    #[test]
    fn the_name_comes_from_the_ssh_settings() {
        assert_eq!(host_name("host alias\nuser me\nhostname box.example\nport 22\n"), Some("box.example"));
        assert_eq!(host_name("host alias\ncanonicalizehostname false\n"), None);
    }

    #[test]
    fn the_last_address_wins_without_a_name_lookup() {
        let found = find(|_| true, &[ip("10.0.0.5")], || panic!("no lookup"), &[]);
        assert_eq!(found, Ok(ip("10.0.0.5")));
    }

    #[test]
    fn a_moved_mac_is_found_by_name_then_history_then_scan() {
        let recent = [ip("10.0.0.5"), ip("10.1.0.6")];
        let at = |wanted: &'static str| move |address: Ipv4Addr| address == ip(wanted);
        assert_eq!(find(at("10.9.0.1"), &recent, || Some(ip("10.9.0.1")), &[]), Ok(ip("10.9.0.1")));
        assert_eq!(find(at("10.1.0.6"), &recent, || None, &[]), Ok(ip("10.1.0.6")));
        assert_eq!(find(at("10.1.0.200"), &recent, || None, &[]), Ok(ip("10.1.0.200")));
        assert_eq!(find(at("10.2.0.254"), &recent, || None, &[subnet(ip("10.2.0.9"))]), Ok(ip("10.2.0.254")));
    }

    #[test]
    fn a_failed_search_lists_each_address_and_subnet_once() {
        let recent = [ip("10.0.0.5"), ip("10.0.0.6")];
        let missing = find(|_| false, &recent, || Some(ip("10.0.0.5")), &[subnet(ip("10.0.0.1"))]).unwrap_err();
        assert_eq!(missing, NotFound { probed: recent.to_vec(), subnets: vec![subnet(ip("10.0.0.1"))] });
    }

    #[test]
    fn overlapping_searches_keep_each_discovered_address() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("addresses");
        let old = ip("10.0.0.1");
        let first = ip("10.0.1.1");
        let second = ip("10.0.2.1");
        remember(&path, old).unwrap();
        let searches_started = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for address in [first, second] {
                let path = &path;
                let searches_started = &searches_started;
                scope.spawn(move || {
                    assert_eq!(read_history(path).unwrap(), [old]);
                    searches_started.wait();
                    remember(path, address).unwrap();
                });
            }
        });
        let history = read_history(&path).unwrap();
        assert_eq!(history.last(), Some(&old));
        assert!(history.contains(&first) && history.contains(&second));
    }
}
