//! Maletines de punta a punta: un hub, dos agentes y carpetas temporales. Lo que se comprueba es
//! sobre todo que nunca se pierde nada.
#![cfg(unix)]

mod comun;

use comun::*;
use rede_agent::briefcase::{self, Update};
use rede_agent::web::Target;
use rede_core::config::Config;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

struct Device {
    name: &'static str,
    home: PathBuf,
    user: PathBuf,
    agent: Option<JoinHandle<std::io::Result<()>>>,
}

impl Drop for Device {
    fn drop(&mut self) {
        if let Some(agent) = self.agent.take() {
            agent.abort();
        }
    }
}

async fn until_state(w: &World, name: &str, online: bool) {
    let has = format!(r#""name":"{name}","online":{online}"#);
    timeout(Duration::from_secs(30), async {
        loop {
            let body = w.http("GET", "/api/devices", "").await.2;
            if String::from_utf8_lossy(&body).contains(&has) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("el hub no lo dice");
}

/// Empareja otro equipo y enciende su agente.
async fn device(w: &World, name: &'static str) -> Device {
    let user = w.user.parent().unwrap().join(name);
    let home = user.join(".rede");
    fs::create_dir_all(&user).unwrap();
    let code = rede_hub::auth::issue_code(&w.home).unwrap();
    let hub = format!("127.0.0.1:{}", w.port);
    rede_agent::join(&home, &hub, Some(name.into()), &code, |_| true)
        .await
        .unwrap();
    let agent = tokio::spawn(rede_agent::run_in(home.clone(), user.clone()));
    until_state(w, name, true).await;
    Device {
        name,
        home,
        user,
        agent: Some(agent),
    }
}

fn add(home: &Path, user: &Path, dir: &Path, peer: &str, id: Option<&str>) -> String {
    fs::create_dir_all(dir).unwrap();
    let mut cfg = Config::load(home, user).unwrap();
    let (id, _) = cfg.add_briefcase(home, user, dir, peer, id).unwrap();
    cfg.save(home).unwrap();
    id
}

/// Un maletín entre «pc» (el original) y «otro» (la copia).
struct Case {
    w: World,
    other: Device,
    id: String,
    here: PathBuf,
    there: PathBuf,
}

async fn case() -> Case {
    let w = world().await;
    let other = device(&w, "otro").await;
    let here = w.user.join("maleta");
    let there = other.user.join("maleta");
    let id = add(&w.home, &w.user, &here, "otro", None);
    add(&other.home, &other.user, &there, "pc", Some(&id));
    Case {
        w,
        other,
        id,
        here,
        there,
    }
}

fn target(w: &World) -> Target {
    Target {
        addr: format!("127.0.0.1:{}", w.port),
        pin: rede_hub::tls::pin(&w.home).unwrap(),
    }
}

fn cookie(w: &World) -> &str {
    w.cookie.trim_start_matches("Cookie: ").trim_end()
}

impl Case {
    async fn try_look(&self) -> std::io::Result<Update> {
        let (home, user) = (&self.w.home, &self.w.user);
        briefcase::prepare(home, user, &self.id, &target(&self.w), cookie(&self.w)).await
    }

    async fn look(&self) -> Update {
        self.try_look().await.unwrap()
    }

    async fn update(&self) {
        let done = self.look().await.apply(false).await.unwrap();
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        let after = self.look().await;
        assert!(after.plan.actions.is_empty(), "{:?}", after.plan.actions);
    }

    fn write(&self, dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// Ruta -> contenido de lo que se ve en una carpeta.
fn files(dir: &Path) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = walkdir(dir)
        .into_iter()
        .filter_map(|p| {
            let rel = p.strip_prefix(dir).unwrap().to_str().unwrap().to_owned();
            (!rel.starts_with('.')).then(|| (rel, fs::read_to_string(&p).unwrap()))
        })
        .collect();
    out.sort();
    out
}

/// Todos los archivos de debajo, sin seguir enlaces.
fn walkdir(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry.file_type().unwrap() {
            t if t.is_dir() => out.extend(walkdir(&entry.path())),
            t if t.is_file() => out.push(entry.path()),
            _ => {}
        }
    }
    out
}

fn trash(home: &Path) -> Vec<String> {
    let mut out: Vec<String> = walkdir(&home.join("trash"))
        .iter()
        .map(|p| fs::read_to_string(p).unwrap())
        .collect();
    out.sort();
    out
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn copia_cambios_borrados_y_conflictos_sin_perder_nada() {
    let c = case().await;
    c.write(&c.here, "a.txt", "a1");
    c.write(&c.here, "sub/canción.txt", "c1");
    c.write(&c.there, "b.txt", "b1");
    c.write(&c.there, "vacio", "");
    // Mirar no cambia nada.
    let seen = c.look().await;
    assert_eq!(seen.plan.actions.len(), 4);
    assert!(!seen.plan.mass);
    assert_eq!(files(&c.there).len(), 2);
    c.update().await;
    let all = pairs(&[
        ("a.txt", "a1"),
        ("b.txt", "b1"),
        ("sub/canción.txt", "c1"),
        ("vacio", ""),
    ]);
    assert_eq!(files(&c.here), all);
    assert_eq!(files(&c.there), all);

    // Cambio, borrado, borrado contra cambio.
    c.write(&c.there, "a.txt", "a2");
    fs::remove_file(c.here.join("b.txt")).unwrap();
    fs::remove_file(c.here.join("vacio")).unwrap();
    c.write(&c.there, "vacio", "ya no");
    let done = c.look().await.apply(true).await.unwrap();
    assert!(done.failed.is_empty(), "{:?}", done.failed);
    let all = pairs(&[
        ("a.txt", "a2"),
        ("sub/canción.txt", "c1"),
        ("vacio", "ya no"),
    ]);
    assert_eq!(files(&c.here), all);
    assert_eq!(files(&c.there), all);
    assert_eq!(trash(&c.w.home), ["a1"], "la versión sustituida aquí");
    assert_eq!(trash(&c.other.home), ["b1"], "lo borrado, allí");

    // Conflicto: el original se queda el nombre y la copia se guarda al lado.
    c.write(&c.here, "a.txt", "original");
    c.write(&c.there, "a.txt", "copia");
    c.update().await;
    let got = files(&c.here);
    assert_eq!(got, files(&c.there));
    assert_eq!(got.len(), 4, "{got:?}");
    assert!(got.contains(&("a.txt".into(), "original".into())));
    let (name, text) = got.iter().find(|(n, _)| n.contains("otro")).unwrap();
    assert!(name.ends_with(").txt") && text == "copia", "{got:?}");

    // Y actualizando desde la copia, con «pc» contestando.
    c.write(&c.here, "desde-pc.txt", "x");
    let (home, user) = (&c.other.home, &c.other.user);
    let from_copy = briefcase::prepare(home, user, &c.id, &target(&c.w), cookie(&c.w))
        .await
        .unwrap();
    assert!(from_copy.apply(false).await.unwrap().failed.is_empty());
    assert_eq!(files(&c.here), files(&c.there));
    assert!(c.there.join("desde-pc.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn sin_marca_o_con_muchos_borrados_se_para() {
    let c = case().await;
    for i in 0..5 {
        c.write(&c.here, &format!("f{i}"), "x");
    }
    c.update().await;
    for dir in [&c.here, &c.there] {
        // Como un disco sin montar: la carpeta está vacía.
        let away = dir.with_extension("fuera");
        fs::rename(dir, &away).unwrap();
        fs::create_dir(dir).unwrap();
        assert!(c.try_look().await.is_err());
        fs::remove_dir(dir).unwrap();
        fs::rename(&away, dir).unwrap();
    }
    assert_eq!((files(&c.here).len(), files(&c.there).len()), (5, 5));

    for i in 0..2 {
        fs::remove_file(c.here.join(format!("f{i}"))).unwrap();
    }
    let seen = c.look().await;
    assert!(seen.plan.mass);
    assert!(seen.apply(false).await.is_err());
    assert_eq!(files(&c.there).len(), 5);
    assert!(c.look().await.apply(true).await.unwrap().failed.is_empty());
    assert_eq!(files(&c.there).len(), 3);
    assert_eq!(trash(&c.other.home), ["x", "x"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn cambiado_entre_mirar_y_aplicar_o_enlace_en_el_destino() {
    let c = case().await;
    c.write(&c.here, "aqui.txt", "1");
    c.write(&c.here, "alli.txt", "1");
    c.write(&c.here, "borrar.txt", "1");
    for i in 0..5 {
        c.write(&c.here, &format!("resto{i}"), "r");
    }
    c.update().await;
    c.write(&c.there, "aqui.txt", "de allí");
    c.write(&c.here, "alli.txt", "de aquí");
    fs::remove_file(c.here.join("borrar.txt")).unwrap();
    c.write(&c.here, "nuevo.txt", "n");
    let seen = c.look().await;
    // Después de mirar, cambia justo lo que se iba a pisar.
    c.write(&c.here, "aqui.txt", "2");
    c.write(&c.there, "alli.txt", "2");
    c.write(&c.there, "borrar.txt", "2");
    let outside = c.w.user.join("fuera.txt");
    fs::write(&outside, "intacto").unwrap();
    std::os::unix::fs::symlink(&outside, c.there.join("nuevo.txt")).unwrap();
    let done = seen.apply(false).await.unwrap();
    assert_eq!(
        (done.applied, done.failed.len()),
        (0, 4),
        "{:?}",
        done.failed
    );
    let read = |p: PathBuf| fs::read_to_string(p).unwrap();
    assert_eq!(read(c.here.join("aqui.txt")), "2");
    assert_eq!(read(c.there.join("alli.txt")), "2");
    assert_eq!(read(c.there.join("borrar.txt")), "2");
    assert_eq!(read(outside), "intacto");
    // La siguiente vez: dos conflictos, lo cambiado se conserva y el enlace no se toca.
    let seen = c.look().await;
    assert_eq!(seen.plan.conflicts, ["alli.txt", "aqui.txt"]);
    assert_eq!(seen.plan.skipped, ["nuevo.txt"]);
    assert!(seen.apply(false).await.unwrap().failed.is_empty());
    assert_eq!(read(c.here.join("borrar.txt")), "2");
}

#[tokio::test(flavor = "multi_thread")]
async fn un_corte_a_mitad_no_pierde_nada_y_se_repite() {
    let mut c = case().await;
    c.write(&c.here, "f", "1");
    for i in 0..5 {
        c.write(&c.here, &format!("resto{i}"), "r");
    }
    c.update().await;
    c.write(&c.here, "f", "2");
    c.write(&c.there, "g", "g");
    let seen = c.look().await;
    c.other.agent.take().unwrap().abort();
    until_state(&c.w, c.other.name, false).await;
    // No se puede ni guardar el manifiesto: error, y todo sigue como estaba.
    assert!(seen.apply(false).await.is_err());
    assert!(!c.here.join("g").exists());
    assert_eq!(fs::read_to_string(c.there.join("f")).unwrap(), "1");
    let (home, user) = (c.other.home.clone(), c.other.user.clone());
    c.other.agent = Some(tokio::spawn(rede_agent::run_in(home, user)));
    until_state(&c.w, c.other.name, true).await;
    c.update().await;
    assert_eq!(files(&c.here), files(&c.there));

    // Cortado después de aplicar y antes de apuntarlo en un lado: sin acuerdo no se borra.
    fs::remove_file(c.other.home.join(format!("briefcases/{}.json", c.id))).unwrap();
    fs::remove_file(c.here.join("f")).unwrap();
    c.update().await;
    assert_eq!(fs::read_to_string(c.here.join("f")).unwrap(), "2");
}

#[tokio::test(flavor = "multi_thread")]
async fn nombres_que_chocan_no_se_tocan() {
    let c = case().await;
    c.write(&c.here, "Foto.txt", "una");
    c.write(&c.there, "foto.txt", "otra");
    c.write(&c.here, "cancio\u{301}n", "la misma");
    c.write(&c.there, "canci\u{f3}n", "la misma");
    let seen = c.look().await;
    assert!(seen.plan.actions.is_empty(), "{:?}", seen.plan.actions);
    assert_eq!(seen.plan.skipped, ["Foto.txt", "foto.txt"]);
    seen.apply(false).await.unwrap();
    assert_eq!((files(&c.here).len(), files(&c.there).len()), (2, 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn un_equipo_ajeno_no_entra_y_quitar_lo_corta() {
    let c = case().await;
    c.write(&c.there, "secreto", "s");
    // Sabe el código y la contraseña, pero «otro» hizo el maletín con «pc».
    let intruder = device(&c.w, "intruso").await;
    let dir = intruder.user.join("maleta");
    add(&intruder.home, &intruder.user, &dir, "otro", None);
    let mut cfg = Config::load(&intruder.home, &intruder.user).unwrap();
    let mine = cfg.briefcases.pop_first().unwrap().1;
    cfg.briefcases.insert(c.id.clone(), mine);
    cfg.save(&intruder.home).unwrap();
    fs::write(dir.join(".rede-briefcase"), &c.id).unwrap();
    let (home, user) = (&intruder.home, &intruder.user);
    let tried = briefcase::prepare(home, user, &c.id, &target(&c.w), cookie(&c.w)).await;
    let why = tried.err().expect("«otro» tenía que negarse").to_string();
    assert!(
        why.contains("briefcase") || why.contains("maletín"),
        "{why}"
    );
    assert!(files(&dir).is_empty());
    // Sin pase o sin sesión no se llega.
    let post =
        c.w.http("POST", "/api/briefcase/otro", "Content-Length: 0\r\n")
            .await;
    assert_eq!(post.0, 401);

    c.look().await;
    let mut cfg = Config::load(&c.other.home, &c.other.user).unwrap();
    cfg.remove_briefcase(&c.other.home, &c.id).unwrap();
    cfg.save(&c.other.home).unwrap();
    assert!(c.try_look().await.is_err());
    assert_eq!(
        files(&c.there),
        pairs(&[("secreto", "s")]),
        "quitar no borra"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn si_el_otro_equipo_esta_actualizando_no_se_toca_nada() {
    let c = case().await;
    c.write(&c.here, "f", "1");
    let seen = c.look().await;
    let dir = c.other.home.join("briefcases");
    fs::create_dir_all(&dir).unwrap();
    let lock = fs::File::create(dir.join(format!("{}.lock", c.id))).unwrap();
    lock.try_lock().unwrap();
    assert!(seen.apply(false).await.is_err());
    assert!(files(&c.there).is_empty());
    drop(lock);
    c.update().await;
}
