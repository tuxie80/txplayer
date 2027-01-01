//! Pure-Rust mDNS (RFC 6762) / DNS-SD (RFC 6763) LAN speaker discovery.
//!
//! Discovers:
//! - **Chromecast / Google Cast** (`_googlecast._tcp.local`)
//! - **AirPlay 1 / RAOP** (`_raop._tcp.local`)
//!
//! Zero external crates; bounds-checked RFC 1035 DNS name decompression with pointer-loop guard.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::lan_audio::{LanDevice, LanProtocol};

const MDNS_MULTICAST_IP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;

pub const SERVICE_GOOGLECAST: &str = "_googlecast._tcp.local";
pub const SERVICE_RAOP: &str = "_raop._tcp.local";

const QTYPE_A: u16 = 1;
const QTYPE_PTR: u16 = 12;
const QTYPE_TXT: u16 = 16;
const QTYPE_SRV: u16 = 33;

const MAX_DNS_NAME_WIRE_LEN: usize = 255;
const MAX_MDNS_PACKETS: usize = 256;
const MAX_MDNS_RECORDS: usize = 2048;
const MAX_RECORDS_PER_PACKET: usize = 256;
const MAX_FOLLOWUP_NAMES: usize = 8;
const MAX_MDNS_QUERY_BYTES: usize = 1200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsRdata {
    A(Ipv4Addr),
    Ptr(String),
    Srv {
        port: u16,
        target: String,
    },
    Txt(Vec<(String, String)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsRecord {
    pub name: String,
    pub rdata: DnsRdata,
}

/// Encodes a standard mDNS query packet for the given domain names & record type.
/// Sets the QU (unicast response preferred) bit so LAN devices reply directly to our ephemeral port.
pub fn build_mdns_query(names: &[&str], qtype: u16, unicast_response: bool) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(64 * names.len().max(1));
    let qdcount = names.len().min(u16::MAX as usize) as u16;
    // Header: ID=0, Flags=0, QDCOUNT, ANCOUNT=0, NSCOUNT=0, ARCOUNT=0
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&qdcount.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());

    let qclass: u16 = if unicast_response { 0x8001 } else { 0x0001 };
    for name in names.iter().take(qdcount as usize) {
        encode_dns_name(name, &mut pkt);
        pkt.extend_from_slice(&qtype.to_be_bytes());
        pkt.extend_from_slice(&qclass.to_be_bytes());
    }
    pkt
}

fn encode_dns_name(name: &str, out: &mut Vec<u8>) {
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        out.push(len as u8);
        out.extend_from_slice(&bytes[..len]);
    }
    out.push(0);
}

/// Safely decodes an RFC 1035 compressed DNS name, returning `(name, next_offset)`.
/// Enforces the 255-octet RFC 1035 wire-length cap and rejects forward/cyclic pointers.
fn read_dns_name(pkt: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut pos = start;
    let mut end_offset = None;
    let mut jumps = 0usize;
    let mut wire_len = 0usize;
    let mut visited_ptrs = HashSet::new();
    visited_ptrs.insert(start);

    loop {
        if pos >= pkt.len() || jumps > 16 {
            return None;
        }
        let len = pkt[pos];
        if len == 0 {
            if wire_len + 1 > MAX_DNS_NAME_WIRE_LEN {
                return None;
            }
            let final_next = end_offset.unwrap_or(pos + 1);
            return Some((labels.join("."), final_next));
        }
        if (len & 0xC0) == 0xC0 {
            if pos + 1 >= pkt.len() {
                return None;
            }
            if end_offset.is_none() {
                end_offset = Some(pos + 2);
            }
            let ptr = (((len & 0x3F) as usize) << 8) | (pkt[pos + 1] as usize);
            if ptr >= pos || ptr >= pkt.len() || !visited_ptrs.insert(ptr) {
                return None;
            }
            pos = ptr;
            jumps += 1;
            continue;
        }
        if (len & 0xC0) != 0 {
            return None;
        }
        let label_len = len as usize;
        wire_len = wire_len.saturating_add(1 + label_len);
        if wire_len >= MAX_DNS_NAME_WIRE_LEN {
            return None;
        }
        let label_start = pos + 1;
        let label_end = label_start + label_len;
        if label_end > pkt.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&pkt[label_start..label_end]).into_owned());
        pos = label_end;
    }
}

fn parse_txt_rdata(data: &[u8]) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let len = data[pos] as usize;
        pos += 1;
        if len == 0 || pos + len > data.len() {
            break;
        }
        let entry = String::from_utf8_lossy(&data[pos..pos + len]);
        if let Some((k, v)) = entry.split_once('=') {
            pairs.push((k.trim().to_string(), v.to_string()));
        } else {
            pairs.push((entry.trim().to_string(), String::new()));
        }
        pos += len;
    }
    pairs
}

/// Parses all resource records (Answer + Authority + Additional) from an mDNS response packet.
pub fn parse_mdns_packet(pkt: &[u8]) -> Vec<DnsRecord> {
    if pkt.len() < 12 || (pkt[2] & 0x80) == 0 {
        return Vec::new();
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    let nscount = u16::from_be_bytes([pkt[8], pkt[9]]) as usize;
    let arcount = u16::from_be_bytes([pkt[10], pkt[11]]) as usize;

    let mut pos = 12usize;
    for _ in 0..qdcount {
        let Some((_, next)) = read_dns_name(pkt, pos) else {
            return Vec::new();
        };
        if next + 4 > pkt.len() {
            return Vec::new();
        }
        pos = next + 4;
    }

    let total_rr = ancount.saturating_add(nscount).saturating_add(arcount);
    let mut records: Vec<DnsRecord> = Vec::new();

    for _ in 0..total_rr {
        if records.len() >= MAX_RECORDS_PER_PACKET {
            break;
        }
        let Some((name, next)) = read_dns_name(pkt, pos) else {
            break;
        };
        if next + 10 > pkt.len() {
            break;
        }
        let rtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        let rdlength = u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]) as usize;
        let rdata_start = next + 10;
        let rdata_end = rdata_start.saturating_add(rdlength);
        if rdata_end > pkt.len() {
            break;
        }
        let rdata_slice = &pkt[rdata_start..rdata_end];

        let parsed = match rtype {
            QTYPE_A if rdlength == 4 => Some(DnsRdata::A(Ipv4Addr::new(
                rdata_slice[0],
                rdata_slice[1],
                rdata_slice[2],
                rdata_slice[3],
            ))),
            QTYPE_PTR => read_dns_name(pkt, rdata_start).map(|(target, _)| DnsRdata::Ptr(target)),
            QTYPE_SRV if rdlength >= 6 => {
                let port = u16::from_be_bytes([rdata_slice[4], rdata_slice[5]]);
                read_dns_name(pkt, rdata_start + 6)
                    .map(|(target, _)| DnsRdata::Srv { port, target })
            }
            QTYPE_TXT => Some(DnsRdata::Txt(parse_txt_rdata(rdata_slice))),
            _ => None,
        };

        if let Some(rdata) = parsed {
            records.push(DnsRecord { name, rdata });
        }
        pos = rdata_end;
    }

    records
}

fn is_valid_lan_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_private()
        && !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_link_local()
        && !ip.is_broadcast()
}

fn sanitize_raop_txt_field(raw: &str, default_val: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && *c != ';')
        .take(64)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        default_val.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Correlates collected mDNS PTR / SRV / TXT / A records into `LanDevice` endpoints.
pub fn correlate_mdns_devices(records: &[DnsRecord]) -> Vec<LanDevice> {
    let mut cast_instances = HashSet::<String>::new();
    let mut raop_instances = HashSet::<String>::new();
    let mut srv_map = HashMap::<String, (u16, String)>::new();
    let mut txt_map = HashMap::<String, HashMap<String, String>>::new();
    let mut a_map = HashMap::<String, Ipv4Addr>::new();

    for rec in records {
        let name_lc = rec.name.to_ascii_lowercase();
        match &rec.rdata {
            DnsRdata::Ptr(target) => {
                if name_lc == SERVICE_GOOGLECAST {
                    cast_instances.insert(target.clone());
                } else if name_lc == SERVICE_RAOP {
                    raop_instances.insert(target.clone());
                }
            }
            DnsRdata::Srv { port, target } => {
                if name_lc.ends_with(SERVICE_GOOGLECAST) {
                    cast_instances.insert(rec.name.clone());
                } else if name_lc.ends_with(SERVICE_RAOP) {
                    raop_instances.insert(rec.name.clone());
                }
                srv_map.insert(name_lc, (*port, target.clone()));
            }
            DnsRdata::Txt(pairs) => {
                let entry = txt_map.entry(name_lc).or_default();
                for (k, v) in pairs {
                    entry.insert(k.to_ascii_lowercase(), v.clone());
                }
            }
            DnsRdata::A(ip) => {
                a_map.insert(name_lc, *ip);
            }
        }
    }

    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();

    // 1) Chromecast devices
    for inst in cast_instances {
        let key = inst.to_ascii_lowercase();
        let Some((port, target)) = srv_map.get(&key) else {
            continue;
        };
        if *port == 0 {
            continue;
        }
        let Some(ip) = a_map.get(&target.to_ascii_lowercase()) else {
            continue;
        };
        if !is_valid_lan_ipv4(*ip) {
            continue;
        }
        let txt = txt_map.get(&key);
        let friendly = txt
            .and_then(|m| m.get("fn"))
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                inst.split('.')
                    .next()
                    .unwrap_or("Chromecast")
                    .to_string()
            });
        let model = txt
            .and_then(|m| m.get("md"))
            .filter(|s| !s.is_empty())
            .cloned();
        let uid = txt
            .and_then(|m| m.get("id"))
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("{ip}:{port}"));
        let id = format!("lan://cast/{uid}");
        if seen_ids.insert(id.clone()) {
            out.push(LanDevice {
                id,
                name: friendly,
                protocol: LanProtocol::Chromecast,
                address: format!("{ip}:{port}"),
                control_url: None,
                rendering_url: None,
                model,
                max_sample_rate: 96_000,
                manual: false,
            });
        }
    }

    // 2) AirPlay 1 / RAOP devices
    for inst in raop_instances {
        let key = inst.to_ascii_lowercase();
        let Some((port, target)) = srv_map.get(&key) else {
            continue;
        };
        if *port == 0 {
            continue;
        }
        let Some(ip) = a_map.get(&target.to_ascii_lowercase()) else {
            continue;
        };
        if !is_valid_lan_ipv4(*ip) {
            continue;
        }
        let txt = txt_map.get(&key);
        let raw_label = inst.split('.').next().unwrap_or("AirPlay Speaker");
        // RAOP instance names typically look like `AABBCCDDEEFF@Living Room`
        let friendly = raw_label
            .split_once('@')
            .map(|(_, right)| right.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(raw_label)
            .to_string();
        let model = txt
            .and_then(|m| m.get("am"))
            .filter(|s| !s.is_empty())
            .cloned();
        let cn = txt
            .and_then(|m| m.get("cn"))
            .map(|s| sanitize_raop_txt_field(s, "0,1"))
            .unwrap_or_else(|| "0,1".into());
        let et = txt
            .and_then(|m| m.get("et"))
            .map(|s| sanitize_raop_txt_field(s, "0"))
            .unwrap_or_else(|| "0".into());
        let id = format!("lan://airplay/{ip}:{port}");
        if seen_ids.insert(id.clone()) {
            out.push(LanDevice {
                id,
                name: friendly,
                protocol: LanProtocol::AirPlay,
                address: format!("{ip}:{port}"),
                control_url: Some(format!("raop://cn={cn};et={et}")),
                rendering_url: None,
                model,
                max_sample_rate: 44_100,
                manual: false,
            });
        }
    }

    out
}

fn build_capped_followup_query(names: &[&str], qtype: u16) -> Option<Vec<u8>> {
    let mut selected: Vec<&str> = Vec::new();
    let mut seen = HashSet::new();
    let mut est_bytes = 12usize;
    for &name in names {
        if selected.len() >= MAX_FOLLOWUP_NAMES {
            break;
        }
        let lc = name.to_ascii_lowercase();
        if !seen.insert(lc) {
            continue;
        }
        let wire_add = name.len().saturating_add(2).saturating_add(4);
        if est_bytes + wire_add > MAX_MDNS_QUERY_BYTES {
            break;
        }
        est_bytes += wire_add;
        selected.push(name);
    }
    if selected.is_empty() {
        return None;
    }
    let pkt = build_mdns_query(&selected, qtype, true);
    (pkt.len() <= MAX_MDNS_QUERY_BYTES).then_some(pkt)
}

/// Runs a short mDNS discovery sweep for Chromecast (`_googlecast._tcp.local`)
/// and AirPlay RAOP (`_raop._tcp.local`) receivers on the local network.
pub fn discover_mdns_devices(timeout: Duration) -> Result<Vec<LanDevice>> {
    let sock = UdpSocket::bind("0.0.0.0:0").context("Binding mDNS UDP socket")?;
    let _ = sock.set_multicast_ttl_v4(255);
    sock.set_read_timeout(Some(Duration::from_millis(140)))?;

    let ptr_query = build_mdns_query(&[SERVICE_GOOGLECAST, SERVICE_RAOP], QTYPE_PTR, true);
    let _ = sock.send_to(&ptr_query, (MDNS_MULTICAST_IP, MDNS_PORT));

    let started = Instant::now();
    let half = timeout / 2;
    let mut records: Vec<DnsRecord> = Vec::new();
    let mut packets_received = 0usize;
    let mut followed_up = false;
    let mut buf = [0u8; 4096];

    while started.elapsed() < timeout
        && packets_received < MAX_MDNS_PACKETS
        && records.len() < MAX_MDNS_RECORDS
    {
        if !followed_up && started.elapsed() >= half {
            followed_up = true;
            // Send targeted SRV/TXT/A follow-ups for any instances whose details haven't arrived yet
            let mut missing_srv = Vec::new();
            let mut missing_a = Vec::new();
            let mut have_srv = HashSet::new();
            let mut have_a = HashSet::new();
            for r in &records {
                match &r.rdata {
                    DnsRdata::Srv { .. } => {
                        have_srv.insert(r.name.to_ascii_lowercase());
                    }
                    DnsRdata::A(_) => {
                        have_a.insert(r.name.to_ascii_lowercase());
                    }
                    _ => {}
                }
            }
            for r in &records {
                match &r.rdata {
                    DnsRdata::Ptr(inst) if !have_srv.contains(&inst.to_ascii_lowercase()) => {
                        missing_srv.push(inst.as_str());
                    }
                    DnsRdata::Srv { target, .. }
                        if !have_a.contains(&target.to_ascii_lowercase()) =>
                    {
                        missing_a.push(target.as_str());
                    }
                    _ => {}
                }
            }
            if let Some(q_srv) = build_capped_followup_query(&missing_srv, QTYPE_SRV) {
                let _ = sock.send_to(&q_srv, (MDNS_MULTICAST_IP, MDNS_PORT));
            }
            if let Some(q_txt) = build_capped_followup_query(&missing_srv, QTYPE_TXT) {
                let _ = sock.send_to(&q_txt, (MDNS_MULTICAST_IP, MDNS_PORT));
            }
            if let Some(q_a) = build_capped_followup_query(&missing_a, QTYPE_A) {
                let _ = sock.send_to(&q_a, (MDNS_MULTICAST_IP, MDNS_PORT));
            }
        }

        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                packets_received += 1;
                let remaining = MAX_MDNS_RECORDS.saturating_sub(records.len());
                records.extend(parse_mdns_packet(&buf[..n]).into_iter().take(remaining));
            }
            Err(_) => continue,
        }
    }

    Ok(correlate_mdns_devices(&records))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_mdns_ptr_query() {
        let pkt = build_mdns_query(&[SERVICE_GOOGLECAST, SERVICE_RAOP], QTYPE_PTR, true);
        assert!(pkt.len() > 24);
        assert_eq!(u16::from_be_bytes([pkt[4], pkt[5]]), 2); // 2 questions
        let (first, next) = read_dns_name(&pkt, 12).expect("decode first qname");
        assert_eq!(first, SERVICE_GOOGLECAST);
        assert_eq!(u16::from_be_bytes([pkt[next], pkt[next + 1]]), QTYPE_PTR);
        assert_eq!(u16::from_be_bytes([pkt[next + 2], pkt[next + 3]]), 0x8001);
    }

    #[test]
    fn parses_compressed_mdns_response_and_correlates_cast_and_airplay() {
        // Construct a synthetic mDNS response packet (QR=1, AA=1) with PTR + SRV + TXT + A for Chromecast
        let mut pkt = vec![0u8; 12];
        pkt[2] = 0x84; // QR=1 (response), AA=1
        pkt[6..8].copy_from_slice(&4u16.to_be_bytes()); // ANCOUNT = 4

        let push_rr = |pkt: &mut Vec<u8>, name: &str, rtype: u16, rdata: &[u8]| {
            encode_dns_name(name, pkt);
            pkt.extend_from_slice(&rtype.to_be_bytes());
            pkt.extend_from_slice(&1u16.to_be_bytes()); // IN
            pkt.extend_from_slice(&120u32.to_be_bytes()); // TTL
            pkt.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
            pkt.extend_from_slice(rdata);
        };

        let inst = "WiiM-Pro._googlecast._tcp.local";
        let host = "wiim-pro.local";

        let mut ptr_rdata = Vec::new();
        encode_dns_name(inst, &mut ptr_rdata);
        push_rr(&mut pkt, SERVICE_GOOGLECAST, QTYPE_PTR, &ptr_rdata);

        let mut srv_rdata = vec![0, 0, 0, 0];
        srv_rdata.extend_from_slice(&8009u16.to_be_bytes());
        encode_dns_name(host, &mut srv_rdata);
        push_rr(&mut pkt, inst, QTYPE_SRV, &srv_rdata);

        let mut txt_rdata = Vec::new();
        for s in ["fn=Living Room Klipsch", "md=WiiM Pro", "id=cast-9988"] {
            txt_rdata.push(s.len() as u8);
            txt_rdata.extend_from_slice(s.as_bytes());
        }
        push_rr(&mut pkt, inst, QTYPE_TXT, &txt_rdata);

        push_rr(&mut pkt, host, QTYPE_A, &[192, 168, 1, 77]);

        let mut recs = parse_mdns_packet(&pkt);
        // Also add an AirPlay RAOP record set directly
        recs.push(DnsRecord {
            name: SERVICE_RAOP.into(),
            rdata: DnsRdata::Ptr("AABBCCDDEEFF@Studio Klipsch._raop._tcp.local".into()),
        });
        recs.push(DnsRecord {
            name: "AABBCCDDEEFF@Studio Klipsch._raop._tcp.local".into(),
            rdata: DnsRdata::Srv {
                port: 5000,
                target: "shairport.local".into(),
            },
        });
        recs.push(DnsRecord {
            name: "AABBCCDDEEFF@Studio Klipsch._raop._tcp.local".into(),
            rdata: DnsRdata::Txt(vec![
                ("am".into(), "ShairportSync".into()),
                ("cn".into(), "0,1".into()),
                ("et".into(), "0,1".into()),
            ]),
        });
        recs.push(DnsRecord {
            name: "shairport.local".into(),
            rdata: DnsRdata::A(Ipv4Addr::new(192, 168, 1, 88)),
        });

        let devs = correlate_mdns_devices(&recs);
        assert_eq!(devs.len(), 2);
        let cast = devs
            .iter()
            .find(|d| d.protocol == LanProtocol::Chromecast)
            .expect("cast device");
        assert_eq!(cast.name, "Living Room Klipsch");
        assert_eq!(cast.address, "192.168.1.77:8009");
        assert_eq!(cast.id, "lan://cast/cast-9988");

        let ap = devs
            .iter()
            .find(|d| d.protocol == LanProtocol::AirPlay)
            .expect("airplay device");
        assert_eq!(ap.name, "Studio Klipsch");
        assert_eq!(ap.address, "192.168.1.88:5000");
        assert_eq!(ap.model.as_deref(), Some("ShairportSync"));
    }

    #[test]
    fn read_dns_name_enforces_255_byte_cap_and_rejects_pointer_amplification() {
        // Five 60-byte labels = 305 wire bytes > RFC 1035 255-byte limit
        let mut long_pkt = vec![0u8; 12];
        for _ in 0..5 {
            long_pkt.push(60);
            long_pkt.extend_from_slice(&[b'a'; 60]);
        }
        long_pkt.push(0);
        assert!(read_dns_name(&long_pkt, 12).is_none());

        // Self-referencing pointer cycle (offset 12 -> label -> ptr back to 12)
        let mut cycle_pkt = vec![0u8; 12];
        cycle_pkt.push(3);
        cycle_pkt.extend_from_slice(b"abc");
        cycle_pkt.extend_from_slice(&[0xC0, 12]);
        assert!(read_dns_name(&cycle_pkt, 12).is_none());

        // Forward pointer amplification chain (offset 12 -> 18) must be rejected
        let mut fwd_pkt = vec![0u8; 12];
        fwd_pkt.push(3);
        fwd_pkt.extend_from_slice(b"abc");
        fwd_pkt.extend_from_slice(&[0xC0, 18]);
        fwd_pkt.push(3);
        fwd_pkt.extend_from_slice(b"def");
        fwd_pkt.push(0);
        assert!(read_dns_name(&fwd_pkt, 12).is_none());
    }

    #[test]
    fn parse_mdns_packet_ignores_query_packets_with_qr_zero() {
        let mut pkt = vec![0u8; 12];
        pkt[2] = 0x00; // QR = 0 (query, not response)
        pkt[6..8].copy_from_slice(&1u16.to_be_bytes());
        encode_dns_name("speaker.local", &mut pkt);
        pkt.extend_from_slice(&QTYPE_A.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&120u32.to_be_bytes());
        pkt.extend_from_slice(&4u16.to_be_bytes());
        pkt.extend_from_slice(&[192, 168, 1, 55]);
        assert!(parse_mdns_packet(&pkt).is_empty());
    }

    #[test]
    fn correlate_mdns_devices_rejects_loopback_non_lan_and_zero_port() {
        let recs = vec![
            DnsRecord {
                name: SERVICE_GOOGLECAST.into(),
                rdata: DnsRdata::Ptr("Evil._googlecast._tcp.local".into()),
            },
            DnsRecord {
                name: "Evil._googlecast._tcp.local".into(),
                rdata: DnsRdata::Srv {
                    port: 8009,
                    target: "loopback.local".into(),
                },
            },
            DnsRecord {
                name: "loopback.local".into(),
                rdata: DnsRdata::A(Ipv4Addr::new(127, 0, 0, 1)),
            },
            DnsRecord {
                name: SERVICE_RAOP.into(),
                rdata: DnsRdata::Ptr("ZeroPort._raop._tcp.local".into()),
            },
            DnsRecord {
                name: "ZeroPort._raop._tcp.local".into(),
                rdata: DnsRdata::Srv {
                    port: 0,
                    target: "lan.local".into(),
                },
            },
            DnsRecord {
                name: "lan.local".into(),
                rdata: DnsRdata::A(Ipv4Addr::new(192, 168, 1, 90)),
            },
        ];
        assert!(correlate_mdns_devices(&recs).is_empty());
    }
}
