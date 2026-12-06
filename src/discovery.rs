//! LAN discovery over mDNS/DNS-SD (`_lkvm._tcp.local.`). All TXT data from the network is untrusted.

use crate::identity::Identity;
use crate::protocol::Os;
use anyhow::{Context, Result};
use flume::Receiver;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};

pub const SERVICE_TYPE: &str = "_lkvm._tcp.local.";
const TXT_VERSION: &str = "6";
const MAX_NAME_CHARS: usize = 64;
const MAX_TRACKED: usize = 64;
const CHANNEL_CAPACITY: usize = 64;

/// A sighting on the LAN. Untrusted: discovery never implies trust; pairing and the Noise
/// handshake authenticate the peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    Found { id: String, name: String, os: Os, addr: SocketAddr },
    Lost { id: String },
}

pub struct Discovery {
    daemon: ServiceDaemon,
    fullname: String,
    events: Receiver<Seen>,
}

fn os_to_txt(os: Os) -> &'static str {
    match os {
        Os::Windows => "Windows",
        Os::MacOS => "MacOS",
    }
}

fn os_from_txt(s: &str) -> Option<Os> {
    match s {
        "Windows" => Some(Os::Windows),
        "MacOS" => Some(Os::MacOS),
        _ => None,
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Unicode format (Cf) characters, bidi overrides, zero-width characters and line/paragraph separators.
fn is_invisible_format(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}' | '\u{070F}' | '\u{08E2}'
        | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{110BD}' | '\u{110CD}'
        | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

/// Strips control and invisible format characters, then keeps at most `MAX_NAME_CHARS` characters
/// (always on a char boundary).
pub fn clamp_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_control() && !is_invisible_format(*c)).take(MAX_NAME_CHARS).collect()
}

/// Turns untrusted TXT values into a `Seen::Found`; `None` for anything malformed.
fn parse_txt(get: impl Fn(&str) -> Option<String>, addr: IpAddr, port: u16) -> Option<Seen> {
    if get("v")? != TXT_VERSION {
        return None;
    }
    let id = get("id")?;
    if !valid_id(&id) {
        return None;
    }
    let os = os_from_txt(&get("os")?)?;
    let name = clamp_name(&get("name").unwrap_or_default());
    Some(Seen::Found { id, name, os, addr: SocketAddr::new(addr, port) })
}

impl Discovery {
    /// Advertises this device and browses for others. Own announcements are filtered out.
    pub fn start(me: &Identity, name: &str, port: u16) -> Result<Discovery> {
        let daemon = ServiceDaemon::new().context("starting mDNS daemon")?;
        match Self::start_on(&daemon, me, name, port) {
            Ok((fullname, events)) => Ok(Discovery { daemon, fullname, events }),
            Err(e) => {
                let _ = daemon.shutdown();
                Err(e)
            }
        }
    }

    fn service(me: &Identity, name: &str, port: u16) -> Result<ServiceInfo> {
        let props = [
            ("v", TXT_VERSION),
            ("id", me.device_id.as_str()),
            ("name", &clamp_name(name)),
            ("os", os_to_txt(Os::current())),
        ];
        let host = format!("lkvm-{}.local.", me.device_id);
        Ok(ServiceInfo::new(SERVICE_TYPE, &me.device_id, &host, "", port, &props[..])
            .context("building mDNS service")?
            .enable_addr_auto())
    }

    fn start_on(daemon: &ServiceDaemon, me: &Identity, name: &str, port: u16) -> Result<(String, Receiver<Seen>)> {
        let info = Self::service(me, name, port)?;
        let fullname = info.get_fullname().to_string();
        daemon.register(info).context("registering mDNS service")?;
        let browse = daemon.browse(SERVICE_TYPE).context("browsing mDNS")?;

        let (tx, rx) = flume::bounded(CHANNEL_CAPACITY);
        let mut tracker = Tracker::new(&me.device_id);
        std::thread::Builder::new().name("lkvm-discovery".into()).spawn(move || {
            while let Ok(event) = browse.recv() {
                let mut out = tracker.stale();
                match event {
                    ServiceEvent::ServiceResolved(svc) => {
                        let addrs: Vec<IpAddr> = svc.get_addresses().iter().map(|a| a.to_ip_addr()).collect();
                        let get = |k: &str| svc.get_property_val_str(k).map(str::to_string);
                        out.extend(tracker.resolved(svc.get_fullname(), get, &addrs, svc.get_port()));
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => out.extend(tracker.removed(&fullname)),
                    _ => {}
                }
                if !dispatch(&mut tracker, &tx, out) {
                    return;
                }
            }
        })?;
        Ok((fullname, rx))
    }

    pub fn events(&self) -> Receiver<Seen> {
        self.events.clone()
    }

    /// Re-announces this device (the same fullname) with a new `name` TXT value.
    pub fn rename(&self, me: &Identity, name: &str, port: u16) -> Result<()> {
        let info = Self::service(me, name, port)?;
        debug_assert_eq!(info.get_fullname(), self.fullname);
        self.daemon.register(info).context("re-registering mDNS service")
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        if let Ok(rx) = self.daemon.unregister(&self.fullname) {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
        }
        if let Ok(rx) = self.daemon.shutdown() {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
        }
    }
}

/// Pure event-handling state: maps mDNS events to `Seen`, bounded and deduplicated.
struct Tracker {
    my_id: String,
    by_fullname: HashMap<String, String>,
    fullnames: HashMap<String, HashSet<String>>,
    known: HashMap<String, (String, Os, SocketAddr)>,
    seen_at: HashMap<String, u64>,
    clock: u64,
    /// Ids whose `Lost` could not be delivered; retried by `stale`.
    lost_pending: HashSet<String>,
}

impl Tracker {
    fn new(my_id: &str) -> Tracker {
        Tracker {
            my_id: my_id.into(),
            by_fullname: HashMap::new(),
            fullnames: HashMap::new(),
            known: HashMap::new(),
            seen_at: HashMap::new(),
            clock: 0,
            lost_pending: HashSet::new(),
        }
    }

    fn resolved(
        &mut self,
        fullname: &str,
        get: impl Fn(&str) -> Option<String>,
        addrs: &[IpAddr],
        port: u16,
    ) -> Vec<Seen> {
        let Some(ip) = pick_addr(addrs) else {
            // Nothing dialable any more: treat as removed.
            return self.removed(fullname);
        };
        let Some(Seen::Found { id, name, os, addr }) = parse_txt(get, ip, port) else { return Vec::new() };
        // The instance label must be the advertised id, so an entry can't claim someone else's id.
        let label = fullname.split('.').next().unwrap_or("");
        if id == self.my_id || !label.eq_ignore_ascii_case(&id) {
            return Vec::new();
        }
        let mut out = Vec::new();
        if !self.by_fullname.contains_key(fullname) {
            if self.by_fullname.len() >= MAX_TRACKED {
                // Evict the least recently seen entry so a flood can't lock out real peers.
                let stalest = self.seen_at.iter().min_by_key(|(_, t)| **t).map(|(f, _)| f.clone());
                if let Some(f) = stalest {
                    log::debug!("discovery: tracking cap reached, evicting {f}");
                    out.extend(self.removed(&f));
                }
            }
            self.by_fullname.insert(fullname.to_string(), id.clone());
        }
        self.clock += 1;
        self.seen_at.insert(fullname.to_string(), self.clock);
        self.fullnames.entry(id.clone()).or_default().insert(fullname.to_string());
        self.lost_pending.remove(&id);
        let entry = (name.clone(), os, addr);
        if self.known.get(&id) != Some(&entry) {
            self.known.insert(id.clone(), entry);
            out.push(Seen::Found { id, name, os, addr });
        }
        out
    }

    fn removed(&mut self, fullname: &str) -> Vec<Seen> {
        let Some(id) = self.by_fullname.remove(fullname) else { return Vec::new() };
        self.seen_at.remove(fullname);
        if let Some(set) = self.fullnames.get_mut(&id) {
            set.remove(fullname);
            if !set.is_empty() {
                return Vec::new();
            }
            self.fullnames.remove(&id);
        }
        if self.known.remove(&id).is_none() {
            return Vec::new();
        }
        vec![Seen::Lost { id }]
    }

    /// `Lost` events that were dropped earlier and are still due.
    fn stale(&mut self) -> Vec<Seen> {
        let ids: Vec<String> = self.lost_pending.drain().collect();
        ids.into_iter().filter(|id| !self.fullnames.contains_key(id)).map(|id| Seen::Lost { id }).collect()
    }

    /// Undo the bookkeeping of an event that could not be delivered so it is emitted again.
    fn undelivered(&mut self, seen: &Seen) {
        match seen {
            Seen::Found { id, .. } => {
                self.known.remove(id);
            }
            Seen::Lost { id } => {
                self.lost_pending.insert(id.clone());
            }
        }
    }
}

/// Best dialable address: private IPv4, then other IPv4, then IPv6; lowest address breaks ties.
/// Loopback, unspecified, multicast and link-local addresses are never usable.
fn pick_addr(addrs: &[IpAddr]) -> Option<IpAddr> {
    let rank = |a: &IpAddr| -> Option<u8> {
        match a {
            IpAddr::V4(v)
                if v.is_loopback()
                    || v.is_unspecified()
                    || v.is_link_local()
                    || v.is_multicast()
                    || v.is_broadcast() =>
            {
                None
            }
            IpAddr::V4(v) => Some(if v.is_private() { 0 } else { 1 }),
            IpAddr::V6(v)
                if v.is_loopback()
                    || v.is_unspecified()
                    || v.is_multicast()
                    || (v.segments()[0] & 0xffc0) == 0xfe80 =>
            {
                None
            }
            IpAddr::V6(_) => Some(2),
        }
    };
    addrs.iter().filter_map(|a| rank(a).map(|r| (r, *a))).min().map(|(_, a)| a)
}

/// Sends events without blocking; undelivered ones are rolled back in the tracker so they are
/// emitted again later. Returns false when the receiver is gone.
fn dispatch(tracker: &mut Tracker, tx: &flume::Sender<Seen>, out: Vec<Seen>) -> bool {
    for seen in out {
        match tx.try_send(seen) {
            Ok(()) => {}
            Err(flume::TrySendError::Full(seen)) => {
                log::debug!("discovery: event queue full, will retry");
                tracker.undelivered(&seen);
            }
            Err(flume::TrySendError::Disconnected(_)) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::time::{Duration, Instant};

    const ID: &str = "0123456789abcdef";
    const IP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9));

    fn parse(pairs: &[(&str, &str)]) -> Option<Seen> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        parse_txt(|k| m.get(k).cloned(), IP, 24800)
    }

    #[test]
    fn txt_parse() {
        let ok = parse(&[("v", "6"), ("id", ID), ("name", "Desk"), ("os", "MacOS")]);
        assert_eq!(
            ok,
            Some(Seen::Found { id: ID.into(), name: "Desk".into(), os: Os::MacOS, addr: SocketAddr::new(IP, 24800) })
        );
        assert!(parse(&[("v", "6"), ("name", "x"), ("os", "MacOS")]).is_none(), "missing id");
        assert!(parse(&[("v", "5"), ("id", ID), ("os", "MacOS")]).is_none(), "wrong version");
        assert!(parse(&[("id", ID), ("os", "MacOS")]).is_none(), "missing version");
        assert!(parse(&[("v", "6"), ("id", ID), ("os", "Linux")]).is_none(), "unknown os");
        assert!(parse(&[("v", "6"), ("id", "../etc"), ("os", "Windows")]).is_none(), "bad id");
    }

    #[test]
    fn txt_name_is_clamped_on_char_boundary() {
        let long = "é".repeat(200);
        match parse(&[("v", "6"), ("id", ID), ("name", &long), ("os", "Windows")]) {
            Some(Seen::Found { name, .. }) => assert_eq!(name.chars().count(), 64),
            other => panic!("unexpected {other:?}"),
        }
        match parse(&[("v", "6"), ("id", ID), ("os", "Windows")]) {
            Some(Seen::Found { name, .. }) => assert_eq!(name, ""),
            other => panic!("unexpected {other:?}"),
        }
    }

    fn txt(id: &str, name: &str, os: &str) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = [("v", "6"), ("id", id), ("name", name), ("os", os)]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn fname(id: &str) -> String {
        format!("{id}._lkvm._tcp.local.")
    }

    const OTHER: &str = "fedcba9876543210";

    #[test]
    fn own_id_is_skipped() {
        let mut t = Tracker::new(ID);
        assert!(t.resolved(&fname(ID), txt(ID, "Me", "MacOS"), &[ip("192.168.1.2")], 1).is_empty());
    }

    #[test]
    fn removed_after_resolved_emits_lost_and_unknown_removed_nothing() {
        let mut t = Tracker::new(ID);
        assert_eq!(t.resolved(&fname(OTHER), txt(OTHER, "Pc", "Windows"), &[ip("192.168.1.5")], 7).len(), 1);
        assert_eq!(t.removed(&fname(OTHER)), vec![Seen::Lost { id: OTHER.into() }]);
        assert!(t.removed(&fname(OTHER)).is_empty());
        assert!(t.removed("nobody._lkvm._tcp.local.").is_empty());
    }

    #[test]
    fn label_mismatch_ignored() {
        let mut t = Tracker::new(ID);
        let out = t.resolved(&fname("1111111111111111"), txt(OTHER, "Evil", "Windows"), &[ip("192.168.1.5")], 7);
        assert!(out.is_empty());
        assert!(t.removed(&fname("1111111111111111")).is_empty());
    }

    #[test]
    fn lost_only_after_last_fullname_removed() {
        let mut t = Tracker::new(ID);
        let a = fname(OTHER);
        let b = format!("{OTHER}._lkvm._tcp.local");
        assert_eq!(t.resolved(&a, txt(OTHER, "Pc", "Windows"), &[ip("192.168.1.5")], 7).len(), 1);
        // second fullname for the same id: same data, so no duplicate Found
        assert!(t.resolved(&b, txt(OTHER, "Pc", "Windows"), &[ip("192.168.1.5")], 7).is_empty());
        assert!(t.removed(&a).is_empty());
        assert_eq!(t.removed(&b), vec![Seen::Lost { id: OTHER.into() }]);
    }

    #[test]
    fn found_deduped_until_changed() {
        let mut t = Tracker::new(ID);
        let f = fname(OTHER);
        assert_eq!(t.resolved(&f, txt(OTHER, "Pc", "Windows"), &[ip("192.168.1.5")], 7).len(), 1);
        assert!(t.resolved(&f, txt(OTHER, "Pc", "Windows"), &[ip("192.168.1.5")], 7).is_empty());
        assert_eq!(t.resolved(&f, txt(OTHER, "Renamed", "Windows"), &[ip("192.168.1.5")], 7).len(), 1);
        assert_eq!(t.resolved(&f, txt(OTHER, "Renamed", "Windows"), &[ip("192.168.1.6")], 7).len(), 1);
    }

    #[test]
    fn address_selection() {
        let pick = |addrs: &[&str]| {
            let addrs: Vec<IpAddr> = addrs.iter().map(|a| ip(a)).collect();
            let mut t = Tracker::new(ID);
            match t.resolved(&fname(OTHER), txt(OTHER, "Pc", "Windows"), &addrs, 7).pop() {
                Some(Seen::Found { addr, .. }) => Some(addr.ip()),
                _ => None,
            }
        };
        // RFC1918 beats public (VPN-like) IPv4 and global IPv6, regardless of order
        assert_eq!(pick(&["8.8.4.4", "2001:db8::1", "192.168.1.5"]), Some(ip("192.168.1.5")));
        assert_eq!(pick(&["172.17.0.1", "10.0.0.9"]), Some(ip("10.0.0.9")), "lowest of equal rank");
        assert_eq!(pick(&["2001:db8::1", "8.8.4.4"]), Some(ip("8.8.4.4")));
        assert_eq!(pick(&["2001:db8::1"]), Some(ip("2001:db8::1")));
        // link-local, loopback, unspecified dropped
        assert_eq!(pick(&["169.254.3.3", "fe80::1", "127.0.0.1", "0.0.0.0"]), None);
        assert_eq!(pick(&["fe80::1", "192.168.1.5"]), Some(ip("192.168.1.5")));
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn tracked_entries_are_capped() {
        let mut t = Tracker::new(ID);
        for n in 0..MAX_TRACKED {
            let id = format!("{:016x}", n + 1);
            assert_eq!(t.resolved(&fname(&id), txt(&id, "x", "Windows"), &[ip("192.168.1.5")], 7).len(), 1);
        }
        assert!(!t.resolved(&fname(OTHER), txt(OTHER, "x", "Windows"), &[ip("192.168.1.5")], 7).is_empty());
        assert_eq!(t.by_fullname.len(), MAX_TRACKED);
    }

    #[test]
    fn name_strips_control_and_bidi() {
        assert_eq!(clamp_name("a\u{202E}b\nc\u{0007}d"), "abcd");
        assert_eq!(clamp_name("a\u{200B}b\u{FEFF}c\u{2028}d\u{00AD}e\u{2060}f"), "abcdef");
    }

    #[test]
    fn dropped_events_are_reemitted() {
        let (tx, rx) = flume::bounded(1);
        let mut t = Tracker::new(ID);
        let a = &[ip("192.168.1.5")][..];
        tx.send(Seen::Lost { id: "filler".into() }).unwrap();
        let out = t.resolved(&fname(OTHER), txt(OTHER, "Pc", "Windows"), a, 7);
        assert!(dispatch(&mut t, &tx, out));
        assert_eq!(rx.drain().count(), 1, "only the filler; Found was dropped");
        let out = t.resolved(&fname(OTHER), txt(OTHER, "Pc", "Windows"), a, 7);
        assert!(dispatch(&mut t, &tx, out));
        assert!(matches!(rx.try_recv(), Ok(Seen::Found { .. })));
        // a dropped Lost is retried on the next event
        tx.send(Seen::Lost { id: "filler".into() }).unwrap();
        let out = t.removed(&fname(OTHER));
        assert!(dispatch(&mut t, &tx, out));
        assert_eq!(rx.drain().count(), 1, "only the filler; Lost was dropped");
        let out = t.stale();
        assert!(dispatch(&mut t, &tx, out));
        assert_eq!(rx.try_recv(), Ok(Seen::Lost { id: OTHER.into() }));
    }

    #[test]
    fn stalest_entry_is_evicted_at_cap() {
        let mut t = Tracker::new(ID);
        let a = &[ip("192.168.1.5")][..];
        let ids: Vec<String> = (0..MAX_TRACKED).map(|n| format!("{:016x}", n + 1)).collect();
        for id in &ids {
            t.resolved(&fname(id), txt(id, "x", "Windows"), a, 7);
        }
        for id in &ids[1..] {
            t.resolved(&fname(id), txt(id, "x", "Windows"), a, 7);
        }
        let out = t.resolved(&fname(OTHER), txt(OTHER, "x", "Windows"), a, 7);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0], Seen::Lost { id: ids[0].clone() });
        assert!(matches!(&out[1], Seen::Found { id, .. } if id == OTHER));
        assert_eq!(t.by_fullname.len(), MAX_TRACKED);
    }

    #[test]
    fn unusable_reresolve_is_removal() {
        let mut t = Tracker::new(ID);
        t.resolved(&fname(OTHER), txt(OTHER, "x", "Windows"), &[ip("192.168.1.5")], 7);
        let out = t.resolved(&fname(OTHER), txt(OTHER, "x", "Windows"), &[ip("169.254.1.1")], 7);
        assert_eq!(out, vec![Seen::Lost { id: OTHER.into() }]);
    }

    fn identity(n: u8) -> Identity {
        Identity {
            device_id: format!("{:016x}", 0xa000_0000_0000_0000u64 + n as u64),
            private_key: [n; 32],
            public_key: [n; 32],
        }
    }

    #[test]
    #[ignore = "needs multicast"]
    fn finds_second_instance() {
        let (a, b) = (identity(1), identity(2));
        let da = Discovery::start(&a, "Alpha", 24800).unwrap();
        let db = Discovery::start(&b, "Beta", 24801).unwrap();
        let (ra, rb) = (da.events(), db.events());
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut a_saw_b, mut b_saw_a) = (false, false);
        while Instant::now() < deadline && !(a_saw_b && b_saw_a) {
            if let Ok(Seen::Found { id, name, .. }) = ra.recv_timeout(Duration::from_millis(100)) {
                assert_ne!(id, a.device_id, "own announcement must be filtered");
                a_saw_b |= id == b.device_id && name == "Beta";
            }
            if let Ok(Seen::Found { id, name, .. }) = rb.recv_timeout(Duration::from_millis(100)) {
                assert_ne!(id, b.device_id, "own announcement must be filtered");
                b_saw_a |= id == a.device_id && name == "Alpha";
            }
        }
        assert!(a_saw_b && b_saw_a, "a_saw_b={a_saw_b} b_saw_a={b_saw_a}");
    }
}
