//! Wake-on-LAN: despertar desde el hub a un equipo dormido de la misma red.
//! La dirección física (MAC) la apunta el hub de su propia tabla ARP cuando el equipo conecta: no se
//! fía de lo que diga el agente, y no sale nunca del hub.

use super::{Shared, now};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rede_core::config::write_atomic;
use rede_core::protocol::SEND_HEADER;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::{Path as FsPath, PathBuf};

pub(crate) type Mac = [u8; 6];

const FILE: &str = "macs.json";
/// Segundos entre dos peticiones de despertar al mismo hub.
const EVERY: u64 = 2;

#[derive(Default)]
pub(crate) struct Wake {
    pub(crate) macs: BTreeMap<String, Mac>,
    file: PathBuf,
    last: u64,
}

impl Wake {
    pub(crate) fn load(home: &FsPath) -> Self {
        let file = home.join(FILE);
        let macs = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            macs,
            file,
            last: 0,
        }
    }

    /// Apunta la MAC con la que ha conectado `name`, si está en la misma red (por Tailscale no hay
    /// ARP: se conserva la última).
    pub(crate) fn learn(&mut self, name: &str, ip: IpAddr) {
        let IpAddr::V4(ip) = ip else { return };
        // Solo Linux tiene esta tabla; el hub en otro sistema no despierta a nadie.
        let Ok(table) = std::fs::read_to_string("/proc/net/arp") else {
            return;
        };
        let Some(mac) = lookup(&table, ip) else {
            return;
        };
        if self.macs.insert(name.to_owned(), mac) != Some(mac) {
            self.save();
        }
    }

    pub(crate) fn forget(&mut self, name: &str) {
        if self.macs.remove(name).is_some() {
            self.save();
        }
    }

    fn save(&self) {
        if let Err(e) = serde_json::to_vec(&self.macs)
            .map_err(std::io::Error::other)
            .and_then(|b| write_atomic(&self.file, &b))
        {
            eprintln!("{FILE}: {e}");
        }
    }
}

fn lookup(table: &str, ip: Ipv4Addr) -> Option<Mac> {
    table.lines().skip(1).find_map(|line| {
        let mut cols = line.split_whitespace();
        if cols.next()?.parse::<Ipv4Addr>().ok()? != ip {
            return None;
        }
        // IP, tipo, indicadores (0x0 = sin resolver), dirección.
        if cols.nth(1)? == "0x0" {
            return None;
        }
        let mut parts = cols.next()?.split(':');
        let mut mac = [0; 6];
        for byte in &mut mac {
            *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
        }
        (mac != [0; 6]).then_some(mac)
    })
}

/// El «paquete mágico»: seis 0xFF y la MAC dieciséis veces.
fn magic(mac: Mac) -> Vec<u8> {
    let mut packet = vec![0xff; 6];
    packet.extend(mac.repeat(16));
    packet
}

fn shout(mac: Mac) -> std::io::Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    let mut to = rede_core::config::ipv4_broadcasts();
    to.push(Ipv4Addr::BROADCAST);
    let packet = magic(mac);
    let mut sent = Err(std::io::ErrorKind::NetworkUnreachable.into());
    for _ in 0..3 {
        for ip in &to {
            match socket.send_to(&packet, (*ip, 9)) {
                Ok(_) => sent = Ok(()),
                Err(e) if sent.is_err() => sent = Err(e),
                Err(_) => {}
            }
        }
    }
    sent
}

pub(crate) async fn wake(
    State(state): State<Shared>,
    Path(device): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !headers.contains_key(SEND_HEADER) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mac = {
        let mut hub = state.lock().await;
        if !hub.devices.contains_key(&device) {
            return StatusCode::NOT_FOUND.into_response();
        }
        let Some(mac) = hub.wake.macs.get(&device).copied() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let t = now();
        if t < hub.wake.last + EVERY {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        hub.wake.last = t;
        mac
    };
    match shout(mac) {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_mac_sale_de_la_tabla_arp() {
        let table = "IP address  HW type  Flags  HW address  Mask  Device\n\
            192.168.1.10 0x1 0x2 aa:bb:cc:00:11:22 * eth0\n\
            192.168.1.11 0x1 0x0 00:00:00:00:00:00 * eth0\n";
        let ip = |n| Ipv4Addr::new(192, 168, 1, n);
        assert_eq!(
            lookup(table, ip(10)),
            Some([0xaa, 0xbb, 0xcc, 0, 0x11, 0x22])
        );
        assert_eq!(lookup(table, ip(11)), None);
        assert_eq!(lookup(table, ip(12)), None);
        let packet = magic([1, 2, 3, 4, 5, 6]);
        assert_eq!(packet.len(), 102);
        assert_eq!(&packet[96..], [1, 2, 3, 4, 5, 6]);
    }
}
