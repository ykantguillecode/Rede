//! La app de Rede. La ventana es solo un panel de control: el agente y el hub corren aparte, como
//! servicios que arrancan solos. Este mismo binario es el que ejecutan esos servicios
//! (`rede-app agent` y `rede-app hub`), sin ventana.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod archivos;
mod commands;
mod llavero;
mod maletines;
mod tailscale;
mod traslado;
mod visor;

use rede_core::config;
use rede_core::service::{HubArgs, Role};
use rede_core::tr;
use std::io;
use std::process::ExitCode;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{
    AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};

/// Sin ventana: lo que ejecuta el arranque automático.
fn service(role: &str, args: &[String]) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    if role == Role::Agent.name() {
        if args.iter().any(|a| a == "--background") {
            rede_core::service::background_log()?;
        }
        return runtime.block_on(rede_agent::run());
    }
    runtime.block_on(rede_hub::run(HubArgs::from_args(args)))
}

fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        // Escondida en la bandeja o minimizada: se trae al frente.
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }
    // Cerrada del todo (sin bandeja, con el panel abierto). En otra tarea, como `abrir_panel`.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(config) = app.config().app.windows.iter().find(|w| w.label == "main") else {
            return;
        };
        match WebviewWindowBuilder::from_config(&app, config).and_then(|b| b.build()) {
            Ok(window) => hook_main(&app, &window),
            Err(e) => eprintln!("main: {e}"),
        }
    });
}

/// Lo que hace la ventana principal: recibir lo que se suelta y, si hay bandeja, esconderse al cerrar.
fn hook_main(app: &AppHandle, window: &WebviewWindow) {
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::DragDrop(drag) = event {
            archivos::arrastre(&handle, "main", drag);
        }
    });
    if app.tray_by_id("rede").is_some() {
        let hidden = window.clone();
        window.on_window_event(move |event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = hidden.hide();
            }
        });
    }
}

/// La ventana pequeña: equipos, transferencias, cola y dónde soltar. Se crea al pedirla.
fn panel(app: &AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window("panel") {
        let _ = window.unminimize();
        window.show()?;
        return window.set_focus();
    }
    let window = WebviewWindowBuilder::new(app, "panel", WebviewUrl::App("panel.html".into()))
        .title("Rede")
        .inner_size(340.0, 520.0)
        .min_inner_size(280.0, 320.0)
        .build()?;
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::DragDrop(drag) = event {
            archivos::arrastre(&handle, "panel", drag);
        }
    });
    Ok(())
}

/// En otra tarea: en Windows, crear una ventana desde un menú la deja colgada.
#[tauri::command]
fn abrir_panel(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        if let Err(e) = panel(&app) {
            eprintln!("panel: {e}");
        }
    });
}

#[tauri::command]
fn abrir_principal(app: AppHandle) {
    show(&app);
}

fn tray_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let open = MenuItem::with_id(
        app,
        "abrir",
        tr!("Open Rede", "Abrir Rede"),
        true,
        None::<&str>,
    )?;
    let small = MenuItem::with_id(app, "panel", tr!("Panel", "Panel"), true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "salir", tr!("Quit", "Salir"), true, None::<&str>)?;
    Menu::with_items(app, &[&open, &small, &quit])
}

/// Tras cambiar de idioma.
fn retranslate_tray(app: &AppHandle) -> tauri::Result<()> {
    if let Some(tray) = app.tray_by_id("rede") {
        tray.set_menu(Some(tray_menu(app)?))?;
    }
    Ok(())
}

fn tray(app: &AppHandle) -> tauri::Result<()> {
    let mut icon = TrayIconBuilder::with_id("rede")
        .menu(&tray_menu(app)?)
        .tooltip("Rede")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "abrir" => show(app),
            "panel" => abrir_panel(app.clone()),
            "salir" => app.exit(0),
            _ => {}
        });
    // Uno propio, pequeño y con margen: el de la ventana se ve mal en algunos paneles.
    icon = icon.icon(tauri::image::Image::from_bytes(include_bytes!(
        "../icons/tray.png"
    ))?);
    icon.build(app)?;
    Ok(())
}

fn window() -> io::Result<()> {
    config::create_home(&config::rede_home()?)?;
    let sesion = archivos::Sesion::default();
    let cwd = std::env::current_dir().unwrap_or_default();
    if let Some((share, paths)) = archivos::argumentos(std::env::args_os().skip(1), &cwd) {
        sesion.pedir(share, paths);
    }
    tauri::Builder::default()
        // Una sola ventana a la vez: abrir Rede otra vez trae la que ya hay al frente.
        .plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            let args = args.into_iter().skip(1).map(Into::into);
            if let Some((share, paths)) = archivos::argumentos(args, cwd.as_ref()) {
                app.state::<archivos::Sesion>().pedir(share, paths);
                let _ = app.emit("pedido", ());
            }
            show(app)
        }))
        .plugin(tauri_plugin_dialog::init())
        .register_asynchronous_uri_scheme_protocol("rede", |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            tauri::async_runtime::spawn(async move {
                responder.respond(visor::serve(app, request).await);
            });
        })
        .manage(sesion)
        .manage(maletines::Mirado::default())
        .invoke_handler(tauri::generate_handler![
            commands::estado,
            commands::ajustes,
            commands::elegir,
            commands::buscar,
            commands::emparejar,
            commands::emparejar_aqui,
            commands::anadir_carpeta,
            commands::quitar_carpeta,
            commands::activar,
            commands::contrasena,
            commands::invitar,
            commands::olvidar,
            commands::abrir_archivos,
            commands::bandeja,
            commands::indexar,
            maletines::maletin_nuevo,
            maletines::maletin_quitar,
            maletines::maletin_ver,
            maletines::maletin_aplicar,
            commands::abrir_bandeja,
            archivos::entrar,
            archivos::entrar_guardada,
            archivos::salir,
            archivos::equipos_hub,
            archivos::listar,
            archivos::notas,
            archivos::nota_enviar,
            archivos::nota_borrar,
            archivos::buscar_archivos,
            archivos::buscar_contenido,
            archivos::descargar,
            archivos::descargar_varios,
            archivos::cancelar,
            archivos::mostrar_descarga,
            archivos::enviar,
            archivos::enviar_soltado,
            archivos::reenviar,
            archivos::en_espera,
            archivos::cancelar_espera,
            archivos::ver_texto,
            commands::anadir_soltado,
            commands::pedido_compartir,
            commands::integraciones,
            commands::integrar,
            archivos::pedido,
            archivos::pedido_enviar,
            archivos::pedido_descartar,
            traslado::transferencias,
            abrir_panel,
            abrir_principal,
            tailscale::tailscale,
            tailscale::tailscale_configurar,
        ])
        .setup(|app| {
            tauri::async_runtime::spawn_blocking(commands::first_run);
            // Sin bandeja (algunos escritorios Linux), cerrar la ventana cierra la app.
            if let Err(e) = tray(app.handle()) {
                eprintln!(
                    "{}",
                    tr!(
                        "warning: no system tray ({e})",
                        "aviso: no hay bandeja ({e})"
                    )
                );
            }
            if let Some(window) = app.get_webview_window("main") {
                hook_main(app.handle(), &window);
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .map_err(io::Error::other)
}

fn main() -> ExitCode {
    if let Ok(home) = config::rede_home() {
        rede_core::i18n::reload(&home);
    }
    // `args` entra en pánico con un nombre que no sea UTF-8; las rutas las relee `window` enteras.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let result = match args.first().map(String::as_str) {
        // El proceso hijo que abre un documento para indexarlo.
        Some(rede_agent::EXTRACT) => {
            return rede_agent::extract(args.get(1).map_or("", String::as_str));
        }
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
        let texts = include_str!("../web/i18n.js");
        let texts: serde_json::Value = serde_json::from_str(
            texts
                .split_once("window.TEXTS = ")
                .unwrap()
                .1
                .trim()
                .trim_end_matches(';'),
        )
        .unwrap();
        let keys = |lang: &str| texts[lang].as_object().unwrap().keys().collect::<Vec<_>>();
        assert_eq!(keys("en"), keys("es"), "faltan textos en un idioma");
        let html = include_str!("../web/index.html");
        for key in html.split("data-i18n=\"").skip(1) {
            let key = key.split('"').next().unwrap();
            assert!(texts["en"][key].is_string(), "sin texto: {key}");
        }
        let panel = include_str!("../web/panel.html");
        for key in panel.split("data-i18n=\"").skip(1) {
            let key = key.split('"').next().unwrap();
            assert!(texts["en"][key].is_string(), "sin texto: {key}");
        }
        let js = concat!(
            include_str!("../web/app.js"),
            include_str!("../web/panel.js")
        );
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
