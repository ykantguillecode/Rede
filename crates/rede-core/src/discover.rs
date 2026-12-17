//! Descubrimiento en la red local con mDNS: "¿quién hay por aquí?" sin servidor central.
//! Cualquiera de la red puede anunciar lo que quiera: encontrar no es confiar. Unirse sigue pidiendo
//! código y huella, y de lo anunciado solo se usan el nombre (limpio), una IPv4 y el puerto.

use crate::tr;
use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub enum Kind {
    Hub,
    /// Un equipo esperando a que lo emparejen.
    Agent,
}

impl Kind {
    fn service(self) -> &'static str {
        match self {
            Kind::Hub => "_rede-hub._tcp.local.",
            Kind::Agent => "_rede-agent._tcp.local.",
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Found {
    pub name: String,
    pub addr: SocketAddr,
}

/// Lo que caben en una lista: más es ruido o alguien molestando.
const MAX_FOUND: usize = 32;

fn error(e: mdns_sd::Error) -> io::Error {
    io::Error::other(format!("mDNS: {e}"))
}

/// mdns-sd guarda sin límite lo que cualquiera le envíe. Para un proceso que no se cierra, como el
/// hub, se tira el anunciador cada cierto tiempo y se crea otro.
/// shortcut: una inundación puede ocupar lo que quepa en un intervalo; quitar si mdns-sd pone topes.
const RECYCLE: Duration = Duration::from_secs(120);

/// Anuncia hasta que termine el proceso.
pub fn advertise_forever(kind: Kind, name: String, port: u16, bind: IpAddr) -> io::Result<()> {
    let mut daemon = Some(advertise(kind, &name, port, bind)?);
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(RECYCLE);
            if let Some(Ok(done)) = daemon.take().map(|d| d.shutdown()) {
                let _ = done.recv_timeout(Duration::from_secs(2));
            }
            daemon = advertise(kind, &name, port, bind)
                .inspect_err(|e| {
                    eprintln!(
                        "{}",
                        tr!(
                            "warning: cannot announce on the network ({e})",
                            "aviso: no puedo anunciar en la red ({e})"
                        )
                    )
                })
                .ok();
        }
    });
    Ok(())
}

/// El anuncio dura mientras no se llame a `shutdown` en el valor devuelto.
pub fn advertise(kind: Kind, name: &str, port: u16, bind: IpAddr) -> io::Result<ServiceDaemon> {
    let daemon = ServiceDaemon::new().map_err(error)?;
    // El hub y el agente solo se ofrecen por IPv4.
    daemon.disable_interface(IfKind::IPv6).map_err(error)?;
    // Nombre de máquina propio (`-rede`) para no pelearse con avahi o Bonjour por `equipo.local`.
    let host = format!("{}-rede.local.", host_label(name));
    let ip = if bind.is_unspecified() {
        String::new()
    } else {
        bind.to_string()
    };
    let mut info = ServiceInfo::new(
        kind.service(),
        truncate(name, 63),
        &host,
        ip,
        port,
        &[("v", "1")][..],
    )
    .map_err(error)?;
    if bind.is_unspecified() {
        // Cada interfaz anuncia sus direcciones, y se actualizan si cambian.
        info = info.enable_addr_auto();
    }
    daemon.register(info).map_err(error)?;
    Ok(daemon)
}

/// Escucha durante `wait` y devuelve lo encontrado.
pub fn browse(kind: Kind, wait: Duration) -> io::Result<Vec<Found>> {
    let daemon = ServiceDaemon::new().map_err(error)?;
    let events = daemon.browse(kind.service()).map_err(error)?;
    let end = Instant::now() + wait;
    let mut seen = BTreeMap::new();
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        let Ok(event) = events.recv_timeout(left) else {
            break;
        };
        let ServiceEvent::ServiceResolved(s) = event else {
            continue;
        };
        let ips = s.addresses.iter().map(|a| a.to_ip_addr());
        remember(&mut seen, kind, &s.fullname, ips, s.port);
    }
    let _ = daemon.shutdown();
    let mut found: Vec<Found> = seen.into_values().collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

fn remember(
    seen: &mut BTreeMap<String, Found>,
    kind: Kind,
    fullname: &str,
    ips: impl Iterator<Item = IpAddr>,
    port: u16,
) {
    let Some(instance) = instance_of(fullname, kind.service()) else {
        return;
    };
    if port == 0 && matches!(kind, Kind::Hub) {
        return;
    }
    // Una entrada por dirección: así un anuncio falso con el mismo nombre no tapa al verdadero,
    // y `join` puede probar todas hasta dar con la huella.
    for ip in ips.filter_map(usable) {
        let key = format!("{} {ip} {port}", fullname.to_lowercase());
        if seen.len() < MAX_FOUND {
            seen.entry(key).or_insert_with(|| Found {
                name: clean(&instance),
                addr: SocketAddr::new(ip.into(), port),
            });
        }
    }
}

fn instance_of(fullname: &str, service: &str) -> Option<String> {
    let cut = fullname.len().checked_sub(service.len() + 1)?;
    let (name, rest) = (fullname.get(..cut)?, fullname.get(cut..)?);
    (rest.starts_with('.') && rest[1..].eq_ignore_ascii_case(service) && !name.is_empty())
        .then(|| name.replace("\\.", ".").replace("\\\\", "\\"))
}

fn usable(ip: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V4(ip) = ip else {
        return None;
    };
    (!ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast())
        .then_some(ip)
}

/// Un nombre ajeno que se va a imprimir: sin secuencias que muevan el cursor o den la vuelta al texto.
fn clean(name: &str) -> String {
    let out: String = name
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(40)
        .collect();
    if out.is_empty() { "?".into() } else { out }
}

fn truncate(name: &str, bytes: usize) -> &str {
    let mut end = name.len().min(bytes);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

fn host_label(name: &str) -> String {
    let label: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(50)
        .collect();
    match label.trim_matches('-') {
        "" => "equipo".into(),
        l => l.to_ascii_lowercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn los_nombres_ajenos_no_controlan_el_terminal() {
        assert_eq!(clean("\x1b[2Jpwn\x07\r\n"), "[2Jpwn");
        assert_eq!(clean("a\u{202e}b"), "ab");
        assert_eq!(clean("\x1b"), "?");
        assert_eq!(clean(&"ñ".repeat(100)).chars().count(), 40);
        assert_eq!(truncate(&"ñ".repeat(40), 63).len(), 62);
        assert_eq!(host_label("PC de Ána"), "pc-de--na");
        assert_eq!(host_label("ñ"), "equipo");
    }

    #[test]
    fn solo_lo_que_sirve_para_conectar() {
        let hub = Kind::Hub.service();
        assert_eq!(
            instance_of(&format!("pi\\.casa.{hub}"), hub).as_deref(),
            Some("pi.casa")
        );
        assert_eq!(instance_of("pi._otro._tcp.local.", hub), None);
        assert_eq!(instance_of(hub, hub), None);

        let mut seen = BTreeMap::new();
        for bad in [
            "127.0.0.1",
            "0.0.0.0",
            "224.0.0.251",
            "255.255.255.255",
            "fe80::1",
        ] {
            remember(
                &mut seen,
                Kind::Hub,
                &format!("x.{hub}"),
                [ip(bad)].into_iter(),
                7070,
            );
        }
        remember(
            &mut seen,
            Kind::Hub,
            &format!("x.{hub}"),
            [ip("10.0.0.1")].into_iter(),
            0,
        );
        assert!(seen.is_empty());

        for i in 0..100 {
            let ips = [ip("192.168.1.9"), ip("192.168.1.2")].into_iter();
            remember(&mut seen, Kind::Hub, &format!("h{i}.{hub}"), ips, 7070);
        }
        assert_eq!(seen.len(), MAX_FOUND);
        assert_eq!(
            seen.values().next().unwrap().addr.to_string(),
            "192.168.1.2:7070"
        );
    }

    /// Usa la red de verdad: `cargo test -p rede-core -- --ignored`.
    #[test]
    #[ignore]
    fn ida_y_vuelta_por_la_red() {
        let _daemon = advertise(Kind::Agent, "prueba rede", 9, ip("0.0.0.0")).unwrap();
        let found = browse(Kind::Agent, Duration::from_secs(3)).unwrap();
        assert!(found.iter().any(|f| f.name == "prueba rede"), "{found:?}");
    }
}
