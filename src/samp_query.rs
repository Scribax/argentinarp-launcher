use serde::Serialize;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub online: bool,
    pub ping_ms: u32,
    pub players: u16,
    pub max_players: u16,
    pub passworded: bool,
    pub hostname: String,
    pub gamemode: String,
    pub language: String,
}

impl Default for ServerStatus {
    fn default() -> Self {
        Self {
            online: false,
            ping_ms: 0,
            players: 0,
            max_players: 500,
            passworded: false,
            hostname: "Argentina Roleplay".to_string(),
            gamemode: "Argentina RP".to_string(),
            language: "Espanol".to_string(),
        }
    }
}

fn read_u32_str(buf: &[u8], off: &mut usize) -> Option<String> {
    if *off + 4 > buf.len() {
        return None;
    }
    let len = u32::from_le_bytes(buf[*off..*off + 4].try_into().ok()?) as usize;
    *off += 4;
    if *off + len > buf.len() {
        return None;
    }
    let slice = &buf[*off..*off + len];
    *off += len;
    Some(String::from_utf8_lossy(slice).to_string())
}

pub fn query_samp_server(host: &str, port: u16) -> ServerStatus {
    let ip: Ipv4Addr = match host.parse() {
        Ok(ip) => ip,
        Err(_) => return ServerStatus::default(),
    };
    let sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(_) => return ServerStatus::default(),
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(1600)));
    let _ = sock.set_write_timeout(Some(Duration::from_millis(1600)));

    let octets = ip.octets();
    let mut pkt = Vec::with_capacity(11);
    pkt.extend_from_slice(b"SAMP");
    pkt.extend_from_slice(&octets);
    pkt.push((port & 0xFF) as u8);
    pkt.push(((port >> 8) & 0xFF) as u8);
    pkt.push(b'i');

    let started = Instant::now();
    if sock.send_to(&pkt, (ip, port)).is_err() {
        return ServerStatus::default();
    }

    let mut resp = [0u8; 1024];
    let n = match sock.recv(&mut resp) {
        Ok(n) if n >= 16 => n,
        _ => return ServerStatus::default(),
    };
    let ping_ms = started.elapsed().as_millis().min(9999) as u32;

    if &resp[0..4] != b"SAMP" || resp[10] != b'i' {
        return ServerStatus::default();
    }

    let data = &resp[11..n];
    if data.len() < 5 {
        return ServerStatus::default();
    }
    let passworded = data[0] != 0;
    let players = u16::from_le_bytes([data[1], data[2]]);
    let max_players = u16::from_le_bytes([data[3], data[4]]);
    let mut off = 5usize;
    let hostname = read_u32_str(data, &mut off).unwrap_or_else(|| "Argentina Roleplay".into());
    let gamemode = read_u32_str(data, &mut off).unwrap_or_else(|| "Argentina RP".into());
    let language = read_u32_str(data, &mut off).unwrap_or_else(|| "Espanol".into());

    ServerStatus {
        online: true,
        ping_ms,
        players,
        max_players,
        passworded,
        hostname,
        gamemode,
        language,
    }
}
