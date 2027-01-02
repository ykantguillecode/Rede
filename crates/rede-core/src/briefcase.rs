//! Maletines: dos carpetas que se mantienen iguales. Aquí está lo que decide qué se hace, sin tocar
//! el disco más que para mirar el marcador: la comparación a tres bandas entre lo que hay en cada
//! lado y el manifiesto de la última actualización. Siempre por huella, nunca por fecha.

use crate::incoming::{clean_name, numbered};
use crate::path::rel_ok;
use crate::tr;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

/// Está en cada carpeta, con el código dentro. Si falta, esa carpeta no es la que era (un disco sin
/// montar): no se toca nada. Empieza por punto: ni se lista ni se sincroniza.
pub const MARKER: &str = ".rede-briefcase";
/// Más archivos que estos no se sincronizan: nunca se usa una lista recortada.
pub const MAX_FILES: usize = 100_000;
/// Desaparecen más que estos (o más de la quinta parte): se pide confirmación aparte.
const MASS: usize = 50;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Item {
    pub path: String,
    pub size: u64,
    pub hash: String,
}

/// Lo que hay en un lado. `blocked` son rutas que existen pero no se pueden leer como archivos
/// normales (enlaces, ocultos...): ni ellas ni lo que haya debajo se toca en ningún lado.
#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Listing {
    pub files: Vec<Item>,
    pub blocked: Vec<String>,
}

/// Ruta (en NFC) -> huella de lo que quedó igual en los dos lados.
pub type Manifest = BTreeMap<String, String>;

pub fn manifest_file(home: &Path, id: &str) -> PathBuf {
    home.join("briefcases").join(format!("{id}.json"))
}

pub fn check_marker(dir: &Path, id: &str) -> io::Result<()> {
    let marker = dir.join(MARKER);
    let ok = std::fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file() && m.len() <= 64)
        && std::fs::read_to_string(&marker).is_ok_and(|text| text == id);
    if ok {
        return Ok(());
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        tr!(
            "the briefcase mark is missing in {}: is that disk connected? Nothing has been touched",
            "falta la marca del maletín en {}: ¿está conectado ese disco? No se ha tocado nada",
            dir.display()
        ),
    ))
}

/// Solo vale como base lo que dicen los dos manifiestos: sin acuerdo no se borra nada.
pub fn agreed(mut a: Manifest, b: &Manifest) -> Manifest {
    a.retain(|path, hash| b.get(path) == Some(hash));
    a
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Here,
    There,
}

impl Side {
    pub fn other(self) -> Side {
        match self {
            Side::Here => Side::There,
            Side::There => Side::Here,
        }
    }
}

/// Lo que se va a hacer. El orden de las variantes es el orden en que se aplican.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// A la papelera: se borró en el otro lado y aquí sigue como estaba.
    Trash {
        on: Side,
        path: String,
        hash: String,
    },
    /// Conflicto: la versión de la copia se aparta con otro nombre.
    Rename {
        on: Side,
        path: String,
        to: String,
        hash: String,
    },
    Copy {
        on: Side,
        from: String,
        to: String,
        /// Lo que tiene que haber en el destino para sustituirlo; `None`: nada.
        expected: Option<String>,
        hash: String,
        size: u64,
    },
}

#[derive(Serialize, Default, Debug)]
pub struct Plan {
    pub actions: Vec<Action>,
    /// Rutas que han cambiado distinto en los dos lados.
    pub conflicts: Vec<String>,
    /// Rutas que no se tocan: nombres que chocan, enlaces...
    pub skipped: Vec<String>,
    /// Desaparecen tantos archivos que hace falta confirmarlo aparte.
    pub mass: bool,
    /// El manifiesto que queda si no se aplica nada; cada acción hecha se apunta con `done`.
    #[serde(skip)]
    pub base: Manifest,
}

impl Plan {
    /// La base sin las rutas que se van a tocar: la que vale mientras se está aplicando.
    pub fn untouched(&self) -> Manifest {
        let mut base = self.base.clone();
        for action in &self.actions {
            match action {
                Action::Trash { path, .. } => {
                    base.remove(&nfc(path));
                }
                Action::Rename { path, to, .. } => {
                    base.remove(&nfc(path));
                    base.remove(&nfc(to));
                }
                Action::Copy { to, .. } => {
                    base.remove(&nfc(to));
                }
            }
        }
        base
    }

    pub fn done(&mut self, action: &Action) {
        match action {
            Action::Trash { path, .. } => {
                self.base.remove(&nfc(path));
            }
            Action::Rename { .. } => {}
            Action::Copy { to, hash, .. } => {
                self.base.insert(nfc(to), hash.clone());
            }
        }
    }
}

pub fn nfc(path: &str) -> String {
    path.nfc().collect()
}

/// Cómo vería la ruta un disco que no distingue mayúsculas ni formas Unicode.
fn folded(path: &str) -> String {
    nfc(path).to_lowercase()
}

/// `a/b/c` -> `a`, `a/b`, `a/b/c`.
fn prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(|(i, _)| &path[..i])
        .chain([path])
}

/// Lo que llega de fuera se comprueba entero antes de usarlo.
fn check(listing: &Listing, base: &Manifest) -> io::Result<()> {
    let paths = (listing.files.iter().map(|f| &f.path)).chain(base.keys());
    let hash_ok = |h: &str| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit());
    let hashes = (listing.files.iter().map(|f| &f.hash)).chain(base.values());
    if listing.files.len() > MAX_FILES
        || !paths.into_iter().all(|p| rel_ok(p))
        || !hashes.into_iter().all(|h| hash_ok(h))
    {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            tr!(
                "the other device sent a file list that is not valid",
                "el otro equipo ha mandado una lista de archivos que no vale"
            ),
        ));
    }
    Ok(())
}

/// Nombre en NFC de cada carpeta -> como está escrita en ese lado.
fn dirs(listing: &Listing) -> BTreeMap<String, &str> {
    let paths = listing.files.iter().map(|f| f.path.as_str());
    paths
        .flat_map(|p| p.match_indices('/').map(|(i, _)| &p[..i]))
        .map(|dir| (nfc(dir), dir))
        .collect()
}

/// `path` con las carpetas que ya existan en el destino escritas como allí (NFC o NFD).
fn written_as(path: &str, dirs: &BTreeMap<String, &str>) -> String {
    let found = (path.match_indices('/').rev())
        .find_map(|(i, _)| Some(format!("{}{}", dirs.get(&nfc(&path[..i]))?, &path[i..])));
    found.unwrap_or_else(|| path.to_owned())
}

/// `sub/nota.txt` + `conflict, pc, 2027-01-01` -> `sub/nota (conflict, pc, 2027-01-01).txt`.
fn conflict_name(path: &str, label: &str, n: u32) -> String {
    let (dir, name) = path.rsplit_once('/').map_or(("", path), |(d, n)| (d, n));
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    let name = numbered(&clean_name(&format!("{stem} ({label}){ext}")), n);
    match dir {
        "" => name,
        _ => format!("{dir}/{name}"),
    }
}

/// `here_original`: en un conflicto, qué versión se queda con el nombre.
pub fn plan(
    base: &Manifest,
    here: &Listing,
    there: &Listing,
    here_original: bool,
    label: &str,
) -> io::Result<Plan> {
    check(here, base)?;
    check(there, base)?;
    let all = || {
        (here.files.iter().chain(&there.files))
            .map(|f| f.path.as_str())
            .chain(base.keys().map(String::as_str))
    };
    // Dos escrituras distintas (mayúsculas) de un mismo nombre, en cualquier tramo de la ruta.
    let mut spellings: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // Solo lo que hay: un nombre que ya solo está en la base no choca con nada.
    let listed = here.files.iter().chain(&there.files);
    for prefix in listed.flat_map(|f| prefixes(&f.path)) {
        spellings
            .entry(folded(prefix))
            .or_default()
            .insert(nfc(prefix));
    }
    let mut bad: BTreeSet<String> = (spellings.iter())
        .filter(|(_, s)| s.len() > 1)
        .map(|(k, _)| k.clone())
        .collect();
    bad.extend((here.blocked.iter().chain(&there.blocked)).map(|p| folded(p)));
    let side = |listing: &Listing, bad: &mut BTreeSet<String>| {
        let mut files = BTreeMap::new();
        for f in &listing.files {
            // En Linux pueden convivir el mismo nombre en NFC y en NFD.
            if files.insert(nfc(&f.path), f.clone()).is_some() {
                bad.insert(folded(&f.path));
            }
        }
        files
    };
    let (h_files, t_files) = (side(here, &mut bad), side(there, &mut bad));
    let keys: BTreeSet<String> = all().map(nfc).collect();
    let mut taken: BTreeSet<String> = spellings.into_keys().collect();
    taken.extend(base.keys().flat_map(|p| prefixes(p)).map(folded));
    let (h_dirs, t_dirs) = (dirs(here), dirs(there));
    let dirs_on = |side: Side| match side {
        Side::Here => &h_dirs,
        Side::There => &t_dirs,
    };
    let mut plan = Plan {
        base: base.clone(),
        skipped: (here.blocked.iter().chain(&there.blocked))
            .cloned()
            .collect(),
        ..Plan::default()
    };
    // Lo que estaba y falta en un solo lado.
    let (mut lost_here, mut lost_there) = (0usize, 0usize);
    for key in keys {
        if prefixes(&folded(&key)).any(|p| bad.contains(p)) {
            plan.skipped.push(key);
            continue;
        }
        let (h, t) = (h_files.get(&key), t_files.get(&key));
        let b = base.get(&key);
        let copy = |on: Side, from: &Item, to: Option<&Item>| Action::Copy {
            on,
            from: from.path.clone(),
            to: match to {
                Some(old) => old.path.clone(),
                None => written_as(&from.path, dirs_on(on)),
            },
            expected: to.map(|f| f.hash.clone()),
            hash: from.hash.clone(),
            size: from.size,
        };
        match (h, t) {
            (None, None) => {
                plan.base.remove(&key);
            }
            (Some(h), Some(t)) if h.hash == t.hash => {
                plan.base.insert(key, h.hash.clone());
            }
            (Some(h), Some(t)) if b == Some(&h.hash) => {
                plan.actions.push(copy(Side::Here, t, Some(h)))
            }
            (Some(h), Some(t)) if b == Some(&t.hash) => {
                plan.actions.push(copy(Side::There, h, Some(t)))
            }
            (Some(h), Some(t)) => {
                let (copy_side, orig, dup) = if here_original {
                    (Side::There, h, t)
                } else {
                    (Side::Here, t, h)
                };
                let to = (1..)
                    .map(|n| conflict_name(&dup.path, label, n))
                    .find(|to| taken.insert(folded(to)))
                    .expect("hay infinitos números");
                plan.conflicts.push(key);
                plan.actions.push(Action::Rename {
                    on: copy_side,
                    path: dup.path.clone(),
                    to: to.clone(),
                    hash: dup.hash.clone(),
                });
                plan.actions.push(Action::Copy {
                    on: copy_side,
                    from: orig.path.clone(),
                    to: dup.path.clone(),
                    expected: None,
                    hash: orig.hash.clone(),
                    size: orig.size,
                });
                plan.actions.push(Action::Copy {
                    on: copy_side.other(),
                    from: to.clone(),
                    to: written_as(&to, dirs_on(copy_side.other())),
                    expected: None,
                    hash: dup.hash.clone(),
                    size: dup.size,
                });
            }
            (Some(h), None) => {
                lost_there += usize::from(b.is_some());
                if b == Some(&h.hash) {
                    plan.actions.push(Action::Trash {
                        on: Side::Here,
                        path: h.path.clone(),
                        hash: h.hash.clone(),
                    });
                } else {
                    plan.actions.push(copy(Side::There, h, None));
                }
            }
            (None, Some(t)) => {
                lost_here += usize::from(b.is_some());
                if b == Some(&t.hash) {
                    plan.actions.push(Action::Trash {
                        on: Side::There,
                        path: t.path.clone(),
                        hash: t.hash.clone(),
                    });
                } else {
                    plan.actions.push(copy(Side::Here, t, None));
                }
            }
        }
    }
    let lost = lost_here.max(lost_there);
    plan.mass = lost > MASS || lost * 5 > base.len();
    // Estable: dentro de cada clase se conserva el orden por ruta.
    plan.actions.sort_by_key(|a| match a {
        Action::Trash { .. } => 0,
        Action::Rename { .. } => 1,
        Action::Copy { .. } => 2,
    });
    plan.skipped.sort();
    plan.skipped.dedup();
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn listing(files: &[(&str, char)]) -> Listing {
        let item = |(path, c): &(&str, char)| Item {
            path: (*path).into(),
            size: 1,
            hash: hash(*c),
        };
        Listing {
            files: files.iter().map(item).collect(),
            blocked: Vec::new(),
        }
    }

    fn base(files: &[(&str, char)]) -> Manifest {
        files.iter().map(|(p, c)| ((*p).into(), hash(*c))).collect()
    }

    fn run(b: &[(&str, char)], h: &[(&str, char)], t: &[(&str, char)]) -> Plan {
        plan(&base(b), &listing(h), &listing(t), true, "conflict, pc").unwrap()
    }

    /// `T here a` borrar, `R there a>b` apartar, `C there a>b` copiar (sustituyendo: `C!`).
    fn short(plan: &Plan) -> Vec<String> {
        let side = |s: &Side| if *s == Side::Here { "here" } else { "there" };
        plan.actions
            .iter()
            .map(|a| match a {
                Action::Trash { on, path, .. } => format!("T {} {path}", side(on)),
                Action::Rename { on, path, to, .. } => format!("R {} {path}>{to}", side(on)),
                Action::Copy {
                    on,
                    from,
                    to,
                    expected,
                    ..
                } => {
                    let bang = if expected.is_some() { "!" } else { "" };
                    format!("C{bang} {} {from}>{to}", side(on))
                }
            })
            .collect()
    }

    #[test]
    fn la_tabla_a_tres_bandas() {
        let (a, b, c) = (("f", 'a'), ("f", 'b'), ("f", 'c'));
        let (no, one): (&[(&str, char)], _) = (&[], |x: (&'static str, char)| [x]);
        type Case<'a> = (
            &'a [(&'a str, char)],
            &'a [(&'a str, char)],
            &'a [(&'a str, char)],
            &'a [&'a str],
        );
        let (a1, b1, c1) = (one(a), one(b), one(c));
        let cases: &[Case] = &[
            // Sin base: nunca se borra.
            (no, &a1, no, &["C there f>f"]),
            (no, no, &a1, &["C here f>f"]),
            (no, &a1, &a1, &[]),
            // Cambiado en un lado.
            (&a1, &b1, &a1, &["C! there f>f"]),
            (&a1, &a1, &b1, &["C! here f>f"]),
            // Cambiado igual en los dos, o sin cambios.
            (&a1, &b1, &b1, &[]),
            (&a1, &a1, &a1, &[]),
            // Borrado e igual en el otro.
            (&a1, no, &a1, &["T there f"]),
            (&a1, &a1, no, &["T here f"]),
            (&a1, no, no, &[]),
            // Borrado contra cambiado: se conserva.
            (&a1, no, &b1, &["C here f>f"]),
            (&a1, &b1, no, &["C there f>f"]),
            // Cambiado distinto en los dos (o nuevo y distinto).
            (
                &a1,
                &b1,
                &c1,
                &[
                    "R there f>f (conflict, pc)",
                    "C there f>f",
                    "C here f (conflict, pc)>f (conflict, pc)",
                ],
            ),
            (
                no,
                &b1,
                &c1,
                &[
                    "R there f>f (conflict, pc)",
                    "C there f>f",
                    "C here f (conflict, pc)>f (conflict, pc)",
                ],
            ),
        ];
        for (b, h, t, want) in cases {
            assert_eq!(short(&run(b, h, t)), *want, "{b:?} {h:?} {t:?}");
        }
    }

    #[test]
    fn el_original_conserva_el_nombre_desde_cualquier_lado() {
        let p = plan(
            &Manifest::new(),
            &listing(&[("d/n.txt", 'a')]),
            &listing(&[("d/n.txt", 'b'), ("d/n (x).txt", 'c')]),
            false,
            "x",
        )
        .unwrap();
        assert!(short(&p).contains(&"R here d/n.txt>d/n (x) (2).txt".to_owned()));
    }

    #[test]
    fn nombres_que_chocan_no_se_tocan() {
        let nfd = "cancio\u{301}n";
        let nfc = "canci\u{f3}n";
        // La misma canción guardada por un Mac y por Linux: es el mismo archivo.
        let same = run(&[], &[(nfd, 'a')], &[(nfc, 'a')]);
        assert!(same.actions.is_empty() && same.skipped.is_empty());
        // Cambiada en el lado NFC: se escribe sobre el nombre que ya había.
        let changed = run(&[(nfc, 'a')], &[(nfd, 'a')], &[(nfc, 'b')]);
        assert_eq!(short(&changed), [format!("C! here {nfc}>{nfd}")]);
        for (h, t) in [
            (vec![("Foto", 'a')], vec![("foto", 'b')]),
            (vec![("Dir/a", 'a')], vec![("dir/b", 'b')]),
            (vec![(nfc, 'a'), (nfd, 'b')], vec![]),
        ] {
            let p = run(&[], &h, &t);
            assert!(p.actions.is_empty() && !p.skipped.is_empty(), "{h:?} {p:?}");
        }
        // Renombrar cambiando solo mayúsculas tampoco borra nada.
        let p = run(&[("a", 'a')], &[("A", 'a')], &[("a", 'a')]);
        assert!(p.actions.is_empty() && p.base == base(&[("a", 'a')]));
    }

    #[test]
    fn la_base_no_choca_y_las_carpetas_se_escriben_como_en_el_destino() {
        let p = run(&[("Foto", 'a')], &[("foto", 'a')], &[("foto", 'a')]);
        assert!(p.skipped.is_empty() && p.base == base(&[("foto", 'a')]));
        let (nfd, nfc) = ("cancio\u{301}n", "canci\u{f3}n");
        let (a, b) = (format!("{nfd}/a"), format!("{nfd}/b"));
        let there = format!("{nfc}/a");
        let p = run(&[], &[(&a, 'a'), (&b, 'b')], &[(&there, 'a')]);
        assert_eq!(short(&p), [format!("C there {b}>{nfc}/b")]);
    }

    #[test]
    fn a_medias_no_hay_base_para_lo_tocado() {
        let old = [("borrado", 'a'), ("cambiado", 'a'), ("quieto", 'a')];
        let here = [("cambiado", 'b'), ("quieto", 'a')];
        let p = run(&old, &here, &old);
        assert_eq!(p.untouched(), base(&[("quieto", 'a')]));
    }

    #[test]
    fn un_enlace_no_cuenta_como_borrado() {
        let mut here = listing(&[]);
        here.blocked = vec!["d".into()];
        let old = base(&[("d/f", 'a')]);
        let p = plan(&old, &here, &listing(&[("d/f", 'a')]), true, "x").unwrap();
        assert!(p.actions.is_empty() && p.base == old);
        assert_eq!(p.skipped, ["d", "d/f"]);
    }

    #[test]
    fn muchos_borrados_piden_confirmacion() {
        let names: Vec<String> = (0..300).map(|i| format!("f{i}")).collect();
        let all: Vec<(&str, char)> = names.iter().map(|n| (n.as_str(), 'a')).collect();
        assert!(!run(&all, &all[50..], &all).mass);
        assert!(run(&all, &all[51..], &all).mass);
        let ten = &all[..10];
        assert!(!run(ten, &all[2..10], ten).mass);
        assert!(run(ten, &all[3..10], ten).mass);
        assert!(run(ten, ten, &[]).mass, "carpeta vaciada");
    }

    #[test]
    fn una_lista_maliciosa_se_rechaza_entera() {
        for bad in ["../x", "/etc/x", "a/../../x", ".ssh/k", ".rede-briefcase"] {
            let evil = listing(&[("bueno", 'a'), (bad, 'a')]);
            let none = Manifest::new();
            assert!(plan(&none, &listing(&[]), &evil, true, "x").is_err());
            let old = base(&[(bad, 'a')]);
            assert!(plan(&old, &listing(&[]), &listing(&[]), true, "x").is_err());
        }
        let mut short_hash = listing(&[("f", 'a')]);
        short_hash.files[0].hash = "a".into();
        assert!(plan(&Manifest::new(), &short_hash, &listing(&[]), true, "x").is_err());
    }

    #[test]
    fn sin_acuerdo_entre_manifiestos_no_hay_base() {
        let a = base(&[("f", 'a'), ("g", 'a'), ("h", 'a')]);
        let b = base(&[("f", 'a'), ("g", 'b')]);
        assert_eq!(agreed(a, &b), base(&[("f", 'a')]));
    }
}
