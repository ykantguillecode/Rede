//! Agente: cada 10 s le dice al hub que este equipo está encendido y qué comparte.

mod scan;

use rede_core::config::{self, Config, validate_name};
use rede_core::protocol::Beat;
use std::io;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::MissedTickBehavior;

fn short_hostname(full: &str) -> &str {
    // macOS devuelve `equipo.local`.
    full.split('.').next().unwrap_or(full)
}

fn default_name() -> io::Result<String> {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(0);
    Ok(short_hostname(&String::from_utf8_lossy(&buf[..len])).to_owned())
}

fn hub_url(addr: &str) -> String {
    let addr = addr.trim_end_matches('/');
    let scheme = if addr.contains("://") { "" } else { "http://" };
    format!("{scheme}{addr}/api/heartbeat")
}

pub async fn run(hub: Option<String>, name: Option<String>) -> io::Result<()> {
    let home = config::rede_home()?;
    let user_home: PathBuf = config::user_home()?;
    let cfg = Config::load(&home, &user_home)?;
    let name = match name.or(cfg.name) {
        Some(n) => n,
        None => default_name()?,
    };
    validate_name(&name)?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(io::Error::other)?;
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_status = String::new();
    println!("agente {name} en marcha (Ctrl-C para parar)");

    let work = async {
        loop {
            tick.tick().await;
            let (home, user_home) = (home.clone(), user_home.clone());
            // Se relee la config en cada vuelta: un share o unshare se nota sin reiniciar.
            let read = tokio::task::spawn_blocking(move || {
                let cfg = Config::load(&home, &user_home)?;
                Ok::<_, io::Error>((scan::scan(&cfg.shares), cfg.hub))
            })
            .await
            .map_err(io::Error::other)
            .and_then(|r| r);
            let status = match read {
                Err(e) => format!("no puedo leer la config: {e}"),
                Ok((shares, cfg_hub)) => {
                    let addr = hub.clone().or(cfg_hub);
                    let url = hub_url(addr.as_deref().unwrap_or("127.0.0.1:7070"));
                    let beat = Beat {
                        name: name.clone(),
                        shares,
                    };
                    match client.post(&url).json(&beat).send().await {
                        Ok(r) if r.status().is_success() => format!("conectado a {url}"),
                        Ok(r) => format!("el hub contesta {}", r.status()),
                        Err(e) => format!("el hub no responde en {url} ({e}). Reintento cada 10 s"),
                    }
                }
            };
            if status != last_status {
                println!("{status}");
                last_status = status;
            }
        }
    };
    tokio::select! {
        r = tokio::signal::ctrl_c() => r,
        r = work => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nombre_y_direccion() {
        assert_eq!(short_hostname("hackintosh.local"), "hackintosh");
        assert_eq!(short_hostname("portatil"), "portatil");
        assert_eq!(
            hub_url("10.42.0.1:7070"),
            "http://10.42.0.1:7070/api/heartbeat"
        );
        assert_eq!(hub_url("http://pi:7070/"), "http://pi:7070/api/heartbeat");
    }
}
