//! La app de Rede. La ventana es solo un panel de control: el agente y el hub corren aparte, como
//! servicios que arrancan solos. Este mismo binario es el que ejecutan esos servicios
//! (`rede-app agent` y `rede-app hub`), sin ventana.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;

use rede_core::config;
use rede_core::discover::{self, Kind};
use std::io;
use std::net::IpAddr;
use std::process::ExitCode;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, WindowEvent};

const PORT: u16 = 7070;

/// Sin ventana: lo que ejecuta el arranque automático.
fn service(role: &str, args: &[String]) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let home = config::rede_home()?;
    if role == "agent" {
        if args.iter().any(|a| a == "--background") {
            config::create_home(&home)?;
            rede_core::service::detach_console(&home.join("agent.log"))?;
        }
        return runtime.block_on(rede_agent::run());
    }
    let bind: IpAddr = args
        .iter()
        .skip_while(|a| *a != "--bind")
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(IpAddr::from([127, 0, 0, 1]));
    if !bind.is_loopback() {
        let _ = config::hostname()
            .and_then(|name| discover::advertise_forever(Kind::Hub, name, PORT, bind))
            .inspect_err(|e| eprintln!("aviso: no puedo anunciar el hub en la red ({e})"));
    }
    runtime.block_on(rede_hub::serve(bind, PORT, Vec::new()))
}

fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn tray(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "abrir", "Abrir Rede", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "salir", "Salir", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;
    let mut icon = TrayIconBuilder::new()
        .menu(&menu)
        .tooltip("Rede")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "abrir" => show(app),
            "salir" => app.exit(0),
            _ => {}
        });
    if let Some(image) = app.default_window_icon() {
        icon = icon.icon(image.clone());
    }
    icon.build(app)?;
    Ok(())
}

fn window() -> io::Result<()> {
    // Una sola ventana a la vez.
    // shortcut: abrirla otra vez no trae la primera al frente; usar tauri-plugin-single-instance.
    let home = config::rede_home()?;
    config::create_home(&home)?;
    let lock = std::fs::File::create(home.join("app.lock"))?;
    lock.try_lock()
        .map_err(|_| io::Error::other("Rede ya está abierta: búscala en la bandeja"))?;
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            commands::estado,
            commands::buscar,
            commands::emparejar,
            commands::emparejar_aqui,
            commands::anadir_carpeta,
            commands::quitar_carpeta,
            commands::activar,
            commands::contrasena,
            commands::invitar,
            commands::olvidar,
        ])
        .setup(|app| {
            // Sin bandeja (algunos escritorios Linux), cerrar la ventana cierra la app.
            match tray(app.handle()) {
                Ok(()) => {
                    if let Some(window) = app.get_webview_window("main") {
                        let hidden = window.clone();
                        window.on_window_event(move |event| {
                            if let WindowEvent::CloseRequested { api, .. } = event {
                                api.prevent_close();
                                let _ = hidden.hide();
                            }
                        });
                    }
                }
                Err(e) => eprintln!("aviso: no hay bandeja ({e})"),
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .map_err(io::Error::other)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some(role @ ("agent" | "hub")) => service(role, &args),
        _ => window(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn la_web_no_interpreta_texto_ajeno() {
        let js = include_str!("../web/app.js");
        for bad in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
        ] {
            assert!(!js.contains(bad), "{bad}");
        }
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let csp = conf["app"]["security"]["csp"].as_str().unwrap();
        assert!(!csp.contains("unsafe") && !csp.contains("https:") && !csp.contains('*'));
    }
}
