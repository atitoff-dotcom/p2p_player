use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;
use tokio::net::UdpSocket;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NatStatus {
    Offline,
    PublicConnectable,
    BehindCgnat,
    BehindNatNoUpnp,
    Unknown,
}

impl NatStatus {
    pub fn short_label(&self) -> &'static str {
        match self {
            NatStatus::Offline => "OFFLINE",
            NatStatus::PublicConnectable => "PUBLIC",
            NatStatus::BehindCgnat => "CGNAT",
            NatStatus::BehindNatNoUpnp => "NAT(no-UPnP)",
            NatStatus::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Clone, Debug)]
pub struct NetworkReport {
    pub local_ip: Option<Ipv4Addr>,
    pub observed_ip: Option<Ipv4Addr>,
    pub observed_port: Option<u16>,
    pub upnp_gateway: Option<String>,
    pub nat_status: NatStatus,
    pub is_likely_wifi_lan: bool,
}

impl NetworkReport {
    pub fn summary_line(&self) -> String {
        let loc = self
            .local_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "none".to_string());
        let obs = match (self.observed_ip, self.observed_port) {
            (Some(ip), Some(p)) => format!("{}:{}", ip, p),
            (Some(ip), None) => ip.to_string(),
            _ => "?".to_string(),
        };
        let gw = self.upnp_gateway.as_deref().unwrap_or("none");
        format!(
            "NET={} local={} ext={} upnp_gw={}",
            self.nat_status.short_label(),
            loc,
            obs,
            gw
        )
    }
}

/// Returns the active outbound IPv4 address chosen by the OS routing table.
/// Sends no packets and needs no Android JNI or special permissions.
pub fn detect_local_ipv4() -> Option<Ipv4Addr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

pub fn is_cgnat_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // 100.64.0.0/10 (RFC 6598 Shared Address Space / Carrier-Grade NAT)
    o[0] == 100 && (o[1] & 0b1100_0000) == 64
}

pub fn is_private_lan_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 192 && o[1] == 168
        || o[0] == 10
        || (o[0] == 172 && (16..=31).contains(&o[1]))
}

/// Runs a fast (<= 2.5s) network & NAT classification probe:
/// 1. Outbound local IPv4 detection
/// 2. RFC 5389 STUN Binding Request -> public ObservedIP:Port
/// 3. Fast SSDP discovery (1.5s timeout, skipped on cellular/CGNAT) -> UPnP IGD presence
pub async fn probe_network() -> NetworkReport {
    let local_ip = detect_local_ipv4();
    let Some(local) = local_ip else {
        return NetworkReport {
            local_ip: None,
            observed_ip: None,
            observed_port: None,
            upnp_gateway: None,
            nat_status: NatStatus::Offline,
            is_likely_wifi_lan: false,
        };
    };

    let likely_lan = is_private_lan_ipv4(local) && !is_cgnat_ipv4(local);

    let (stun_res, upnp_gw) = tokio::join!(
        stun_observed_addr(),
        async {
            if likely_lan {
                ssdp_find_igd_gateway(Duration::from_millis(1500)).await
            } else {
                None
            }
        }
    );

    let (observed_ip, observed_port) = match stun_res {
        Some((ip, port)) => (Some(ip), Some(port)),
        None => (None, None),
    };

    let nat_status = if is_cgnat_ipv4(local) {
        NatStatus::BehindCgnat
    } else if let Some(obs) = observed_ip {
        if obs == local {
            NatStatus::PublicConnectable
        } else if is_cgnat_ipv4(obs) || is_private_lan_ipv4(obs) {
            NatStatus::BehindCgnat
        } else if upnp_gw.is_some() {
            NatStatus::PublicConnectable
        } else if local.octets()[0] == 10 {
            // Mobile carriers commonly assign 10.0.0.0/8 behind CGNAT with no UPnP gateway
            NatStatus::BehindCgnat
        } else {
            NatStatus::BehindNatNoUpnp
        }
    } else if upnp_gw.is_none() && local.octets()[0] == 10 {
        NatStatus::BehindCgnat
    } else if likely_lan && upnp_gw.is_none() {
        NatStatus::BehindNatNoUpnp
    } else {
        NatStatus::Unknown
    };

    NetworkReport {
        local_ip: Some(local),
        observed_ip,
        observed_port,
        upnp_gateway: upnp_gw,
        nat_status,
        is_likely_wifi_lan: likely_lan,
    }
}

const STUN_SERVERS: &[&str] = &[
    "stun.l.google.com:19302",
    "stun.cloudflare.com:3478",
    "stun1.l.google.com:19302",
];

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;

/// Minimal RFC 5389 STUN Binding Request over IPv4 UDP.
async fn stun_observed_addr() -> Option<(Ipv4Addr, u16)> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let tx_id: [u8; 12] = [0xA1, 0xB2, 0xC3, 0xD4, 0x05, 0x06, 0x07, 0x08, 0x11, 0x22, 0x33, 0x44];

    // 20-byte STUN Binding Request header
    let mut req = [0u8; 20];
    req[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // Binding Request
    req[2..4].copy_from_slice(&0x0000u16.to_be_bytes()); // Message Length = 0
    req[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    req[8..20].copy_from_slice(&tx_id);

    for server in STUN_SERVERS {
        let Ok(addrs) = tokio::time::timeout(
            Duration::from_millis(1200),
            tokio::net::lookup_host(server),
        )
        .await
        else {
            continue;
        };
        let Ok(addrs) = addrs else { continue };
        let Some(v4_addr) = addrs.into_iter().find(|a| a.is_ipv4()) else {
            continue;
        };

        if sock.send_to(&req, v4_addr).await.is_err() {
            continue;
        }

        let mut buf = [0u8; 512];
        let Ok(Ok((len, _))) =
            tokio::time::timeout(Duration::from_millis(1200), sock.recv_from(&mut buf)).await
        else {
            continue;
        };

        if let Some(parsed) = parse_stun_response(&buf[..len], &tx_id) {
            return Some(parsed);
        }
    }
    None
}

fn parse_stun_response(buf: &[u8], expected_tx_id: &[u8; 12]) -> Option<(Ipv4Addr, u16)> {
    if buf.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
    if msg_type != 0x0101 {
        // Not Binding Success Response
        return None;
    }
    let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    if cookie != STUN_MAGIC_COOKIE || &buf[8..20] != expected_tx_id {
        return None;
    }

    let msg_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let end = (20 + msg_len).min(buf.len());
    let mut pos = 20;

    while pos + 4 <= end {
        let attr_type = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let attr_len = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4;
        if pos + attr_len > end {
            break;
        }
        let val = &buf[pos..pos + attr_len];

        // 0x0020 = XOR-MAPPED-ADDRESS, 0x0001 = MAPPED-ADDRESS
        if attr_type == 0x0020 && val.len() >= 8 && val[1] == 0x01 {
            let xport = u16::from_be_bytes([val[2], val[3]]) ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            let xip = u32::from_be_bytes([val[4], val[5], val[6], val[7]]) ^ STUN_MAGIC_COOKIE;
            return Some((Ipv4Addr::from(xip), xport));
        } else if attr_type == 0x0001 && val.len() >= 8 && val[1] == 0x01 {
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            return Some((ip, port));
        }

        // STUN attributes are padded to 4-byte boundaries
        let padded = (attr_len + 3) & !3;
        pos += padded;
    }
    None
}

/// Fast SSDP M-SEARCH for UPnP InternetGatewayDevice (1.5s timeout max per spec).
async fn ssdp_find_igd_gateway(timeout: Duration) -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let msearch = concat!(
        "M-SEARCH * HTTP/1.1\r\n",
        "HOST: 239.255.255.250:1900\r\n",
        "MAN: \"ssdp:discover\"\r\n",
        "MX: 1\r\n",
        "ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n",
        "\r\n"
    );
    let target = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900));
    let _ = sock.send_to(msearch.as_bytes(), target).await;

    let mut buf = [0u8; 2048];
    let Ok(Ok((len, src))) = tokio::time::timeout(timeout, sock.recv_from(&mut buf)).await else {
        return None;
    };

    let text = String::from_utf8_lossy(&buf[..len]);
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("location:") {
            let loc = line[9..].trim();
            if !loc.is_empty() {
                return Some(loc.to_string());
            }
        }
    }
    Some(src.ip().to_string())
}
