//! Parcours du dossier personnel : arbre pour la treemap et recommandations.
//! Lecture seule : ce module ne supprime rien.

use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use serde::Serialize;
use serde_json::{json, Value};

use crate::rules::{self, Action, Class};

const TREE_DEPTH: usize = 5;
const SIZE_DEPTH: usize = 8;
const MIN_NODE: u64 = 40 << 20;
const MIN_REC: u64 = 20 << 20;
const MAX_KIDS: usize = 28;
const MAX_DENIED: usize = 20;

#[derive(Serialize)]
pub struct Node {
    n: String,
    p: String,
    s: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    c: Vec<Node>,
    #[serde(skip_serializing_if = "is_false")]
    o: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

struct Found {
    path: PathBuf,
    title: String,
    class: Class,
    note: &'static str,
}

struct Ctx<'a> {
    home: &'a Path,
    dev: Option<u64>,
    skip: Vec<PathBuf>,
    sizes: Mutex<HashMap<PathBuf, u64>>,
    found: Mutex<Vec<Found>>,
    denied: Mutex<Vec<PathBuf>>,
    #[cfg_attr(not(unix), allow(dead_code))]
    links: Mutex<HashSet<(u64, u64)>>,
    progress: &'a AtomicU64,
}

pub struct ScanResult {
    pub data: Value,
    /// Indexé comme les identifiants `r<i>` envoyés à la page.
    pub targets: Vec<(PathBuf, Action)>,
}

/// Taille occupée sur le disque (comme `du`), pas la taille apparente.
#[cfg(unix)]
fn alloc(m: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    m.blocks() * 512
}

#[cfg(windows)]
fn alloc(m: &Metadata) -> u64 {
    use std::os::windows::fs::MetadataExt;
    // Fichiers OneDrive « à la demande » : rien n'est stocké localement.
    const CLOUD_ONLY: u32 = 0x1000 | 0x40000 | 0x400000;
    if m.file_attributes() & CLOUD_ONLY != 0 {
        0
    } else {
        m.len()
    }
}

#[cfg(not(any(unix, windows)))]
fn alloc(m: &Metadata) -> u64 {
    m.len()
}

#[cfg(unix)]
fn dev(m: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(m.dev())
}

#[cfg(not(unix))]
fn dev(_: &Metadata) -> Option<u64> {
    None
}

/// Un fichier à plusieurs liens physiques n'est compté qu'une fois, comme `du`.
#[cfg(unix)]
fn first_link(ctx: &Ctx, m: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    m.nlink() < 2 || ctx.links.lock().unwrap().insert((m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn first_link(_: &Ctx, _: &Metadata) -> bool {
    true
}

pub fn rel_path(home: &Path, rel: &str) -> PathBuf {
    let mut p = home.to_path_buf();
    p.extend(rel.split('/'));
    p
}

/// Chemin affiché : `~/a/b`, séparateur `/` sur tous les systèmes.
pub fn disp(home: &Path, p: &Path) -> String {
    match p.strip_prefix(home) {
        Ok(r) if r.as_os_str().is_empty() => "~".into(),
        Ok(r) => {
            let parts: Vec<String> = r.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            format!("~/{}", parts.join("/"))
        }
        Err(_) => p.display().to_string(),
    }
}

fn name_of(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Vrai si `dir` est dans un projet de l'utilisateur, et pas dans un outil installé : retirer le
/// `node_modules` d'une extension d'éditeur ou d'un paquet global casse l'outil pour de bon.
fn in_project(home: &Path, dir: &Path) -> bool {
    let Some(rel) = dir.parent().and_then(|p| p.strip_prefix(home).ok()) else { return false };
    rel.components().enumerate().all(|(i, c)| {
        let n = c.as_os_str().to_string_lossy();
        !n.starts_with('.')
            && n != "node_modules"
            && (i > 0 || !["Library", "Applications", "AppData", "snap", "go"].contains(&n.as_ref()))
    })
}

/// Dossiers régénérables reconnus à leur nom et au fichier de projet voisin.
fn detect(ctx: &Ctx, dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else { return false };
    let parent = dir.parent().unwrap_or(dir);
    let beside = |files: &[&str]| files.iter().any(|f| parent.join(f).is_file());
    let (kind, class, note) = match name {
        "node_modules" if beside(&["package.json"]) => {
            ("node_modules", Class::Review, "Recréé par npm / pnpm / yarn install")
        }
        ".next" if beside(&["package.json"]) => {
            ("Build Next.js", Class::Safe, "Régénéré par next build / next dev")
        }
        ".nuxt" | ".svelte-kit" | ".turbo" if beside(&["package.json"]) => {
            ("Build web", Class::Safe, "Régénéré au prochain build")
        }
        "target" if beside(&["Cargo.toml"]) => ("Build Rust", Class::Safe, "Régénéré par cargo build"),
        "target" if beside(&["pom.xml"]) => ("Build Maven", Class::Safe, "Régénéré par mvn package"),
        "build" if beside(&["build.gradle", "build.gradle.kts"]) => {
            ("Build Gradle", Class::Safe, "Régénéré au prochain build Java / Android")
        }
        "build" if beside(&["pubspec.yaml"]) => ("Build Flutter", Class::Safe, "Régénéré par flutter build"),
        "Pods" if beside(&["Podfile"]) => ("Pods iOS", Class::Review, "Recréé par pod install"),
        ".venv" | "venv" if dir.join("pyvenv.cfg").is_file() => {
            ("Environnement Python", Class::Review, "Recréé par uv sync / pip install")
        }
        _ => return false,
    };
    if !in_project(ctx.home, dir) {
        return false;
    }
    let title = format!("{kind} — {}", project_name(ctx.home, parent));
    ctx.found.lock().unwrap().push(Found { path: dir.to_path_buf(), title, class, note });
    true
}

/// Nom du projet, précédé de son parent quand il ne dit rien à lui seul (`boutique/web`).
fn project_name(home: &Path, dir: &Path) -> String {
    const VAGUE: &[&str] = &["app", "web", "api", "client", "server", "frontend", "backend", "ios", "android", "src"];
    let name = name_of(dir);
    match dir.parent().filter(|p| *p != home && VAGUE.contains(&name.as_str())) {
        Some(p) => format!("{}/{name}", name_of(p)),
        None => name,
    }
}

fn entries(ctx: &Ctx, path: &Path) -> (u64, Vec<(PathBuf, u64)>) {
    let mut files = 0;
    let mut dirs = Vec::new();
    match fs::read_dir(path) {
        Err(e) => {
            if e.kind() == ErrorKind::PermissionDenied {
                ctx.denied.lock().unwrap().push(path.to_path_buf());
            }
        }
        Ok(rd) => {
            for entry in rd.flatten() {
                let Ok(m) = entry.metadata() else { continue };
                let ft = m.file_type();
                if ft.is_symlink() {
                    continue;
                }
                if !ft.is_dir() {
                    if first_link(ctx, &m) {
                        files += alloc(&m);
                    }
                    continue;
                }
                let p = entry.path();
                if (ctx.dev.is_some() && dev(&m) != ctx.dev) || ctx.skip.contains(&p) {
                    continue;
                }
                dirs.push((p, alloc(&m)));
            }
        }
    }
    (files, dirs)
}

fn walk(ctx: &Ctx, path: &Path, own: u64, depth: usize, in_match: bool) -> (u64, Option<Node>) {
    ctx.progress.fetch_add(1, Ordering::Relaxed);
    let hit = !in_match && detect(ctx, path);
    let (files, dirs) = entries(ctx, path);
    let parts: Vec<(u64, Option<Node>)> =
        dirs.par_iter().map(|(p, s)| walk(ctx, p, *s, depth + 1, in_match || hit)).collect();
    let total = own + files + parts.iter().map(|p| p.0).sum::<u64>();
    if hit || depth <= SIZE_DEPTH {
        ctx.sizes.lock().unwrap().insert(path.to_path_buf(), total);
    }
    finish(ctx, path, total, depth, parts.into_iter().filter_map(|p| p.1).collect())
}

fn finish(ctx: &Ctx, path: &Path, total: u64, depth: usize, mut kids: Vec<Node>) -> (u64, Option<Node>) {
    if depth > TREE_DEPTH {
        return (total, None);
    }
    kids.retain(|k| k.s >= MIN_NODE);
    kids.sort_by_key(|k| std::cmp::Reverse(k.s));
    kids.truncate(MAX_KIDS);
    let p = disp(ctx.home, path);
    let rest = total.saturating_sub(kids.iter().map(|k| k.s).sum());
    if !kids.is_empty() && rest > MIN_NODE {
        kids.push(Node { n: "autres".into(), p: format!("{p}/…"), s: rest, c: vec![], o: true });
        kids.sort_by_key(|k| std::cmp::Reverse(k.s));
    }
    let n = if depth == 0 { "~".into() } else { name_of(path) };
    (total, Some(Node { n, p, s: total, c: kids, o: false }))
}

struct Rec {
    path: PathBuf,
    title: String,
    class: Class,
    action: Action,
    note: &'static str,
    size: u64,
}

pub fn scan(home: &Path, progress: &AtomicU64) -> ScanResult {
    let root = fs::symlink_metadata(home).ok();
    let ctx = Ctx {
        home,
        dev: root.as_ref().and_then(dev),
        skip: rules::skip_walk().iter().map(|r| rel_path(home, r)).collect(),
        sizes: Mutex::new(HashMap::new()),
        found: Mutex::new(Vec::new()),
        denied: Mutex::new(Vec::new()),
        links: Mutex::new(HashSet::new()),
        progress,
    };

    // Le dossier personnel n'est pas lui-même un build, même s'il s'appelle « target ».
    let tree = walk(&ctx, home, root.as_ref().map_or(0, alloc), 0, false).1;
    let sizes = ctx.sizes.into_inner().unwrap();
    let mut seen = HashSet::new();
    let mut recs: Vec<Rec> = Vec::new();
    let mut push = |recs: &mut Vec<Rec>, path: PathBuf, title: String, class, action, note| {
        // Sans taille mesurée, le dossier est absent, ou c'est un lien ou un autre disque : le retirer
        // ne libérerait rien ici.
        if let Some(&size) = sizes.get(&path) {
            if seen.insert(path.clone()) {
                recs.push(Rec { path, title, class, action, note, size });
            }
        }
    };

    for r in rules::rules() {
        push(&mut recs, rel_path(home, r.rel), r.title.into(), r.class, r.action, r.note);
    }
    for (dir, title) in [(dirs::download_dir(), "Téléchargements"), (dirs::video_dir(), "Vidéos")] {
        if let Some(d) = dir.filter(|d| d.starts_with(home) && d != home) {
            push(&mut recs, d, title.into(), Class::Review, Action::Open, "Données personnelles : trier à la main");
        }
    }
    for ch in rules::children() {
        let Ok(rd) = fs::read_dir(rel_path(home, ch.rel)) else { continue };
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) && !rules::kept(ch, &e.file_name().to_string_lossy()) {
                let title = format!("{}{}", ch.prefix, e.file_name().to_string_lossy());
                push(&mut recs, e.path(), title, Class::Safe, Action::Trash, ch.note);
            }
        }
    }
    for f in ctx.found.into_inner().unwrap() {
        push(&mut recs, f.path, f.title, f.class, Action::Trash, f.note);
    }

    recs.retain(|r| r.size >= MIN_REC);
    // Un élément contenu dans un autre élément supprimable ferait doublon.
    let outer: Vec<PathBuf> = recs.iter().filter(|r| r.action != Action::Open).map(|r| r.path.clone()).collect();
    recs.retain(|r| !outer.iter().any(|o| o != &r.path && r.path.starts_with(o)));
    recs.sort_by(|a, b| (a.class != Class::Safe).cmp(&(b.class != Class::Safe)).then(b.size.cmp(&a.size)));

    let mut targets = Vec::new();
    let recs_json: Vec<Value> = recs
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let (a, cmd) = match r.action {
                Action::Trash => ("trash", None),
                Action::Empty => ("empty", None),
                Action::Open => ("open", None),
                Action::Cmd(c) => ("cmd", Some(c)),
            };
            let v = json!({
                "id": format!("r{i}"), "p": disp(home, &r.path), "t": r.title,
                "c": if r.class == Class::Safe { "safe" } else { "review" },
                "s": r.size, "note": r.note, "a": a, "cmd": cmd,
            });
            targets.push((r.path, r.action));
            v
        })
        .collect();

    let mut denied: Vec<String> = ctx.denied.into_inner().unwrap().iter().map(|p| disp(home, p)).collect();
    denied.sort();
    denied.dedup();
    let denied_count = denied.len();
    denied.truncate(MAX_DENIED);

    let excluded: Vec<Value> = rules::excluded()
        .iter()
        .filter(|(rel, _)| rel_path(home, rel).exists())
        .map(|(rel, note)| json!([format!("~/{rel}"), note]))
        .collect();
    let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);

    ScanResult {
        data: json!({
            "tree": tree, "recs": recs_json, "excluded": excluded,
            "denied": denied, "deniedCount": denied_count,
            "free": fs2::available_space(home).unwrap_or(0),
            "total": fs2::total_space(home).unwrap_or(0),
            "files": progress.load(Ordering::Relaxed), "at": at,
            "os": std::env::consts::OS,
        }),
        targets,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Home(PathBuf);

    impl Home {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nettoyage-disque-{}-{name}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Home(dir.canonicalize().unwrap())
        }

        /// Un fichier de `mb` mégaoctets réellement écrits ; vide si 0.
        fn file(&self, rel: &str, mb: usize) -> &Self {
            let p = rel_path(&self.0, rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, vec![7u8; mb << 20]).unwrap();
            self
        }

        fn scan(&self) -> Value {
            scan(&self.0, &AtomicU64::new(0)).data
        }

        fn recs(&self) -> Vec<(String, String, u64)> {
            let text = |v: &Value| v.as_str().unwrap().to_string();
            let data = self.scan();
            let recs = data["recs"].as_array().unwrap();
            recs.iter().map(|r| (text(&r["p"]), text(&r["t"]), r["s"].as_u64().unwrap() >> 20)).collect()
        }

        fn paths(&self) -> Vec<String> {
            self.recs().into_iter().map(|r| r.0).collect()
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn les_builds_d_un_projet_sont_proposes() {
        let h = Home::new("projets");
        h.file("code/boutique/web/package.json", 0)
            .file("code/boutique/web/node_modules/lib/a.js", 21)
            .file("code/boutique/web/.next/b.js", 22)
            .file("code/outil/Cargo.toml", 0)
            .file("code/outil/target/debug/c", 23);
        let titles: Vec<String> = h.recs().into_iter().map(|r| r.1).collect();
        // Sans risque d'abord, puis par taille
        assert_eq!(titles, ["Build Rust — outil", "Build Next.js — boutique/web", "node_modules — boutique/web"]);
    }

    #[test]
    fn un_outil_installe_n_est_jamais_propose() {
        let h = Home::new("outils");
        for tool in [
            ".vscode/extensions/ext",
            ".nvm/versions/node/v22/lib/node_modules/cli",
            "Library/Application Support/App",
            "code/projet/node_modules/paquet",
        ] {
            h.file(&format!("{tool}/package.json"), 0).file(&format!("{tool}/node_modules/a.js"), 21);
        }
        assert_eq!(h.paths(), Vec::<String>::new());
    }

    #[test]
    fn un_dossier_target_sans_cargo_toml_est_une_donnee() {
        let h = Home::new("donnees");
        h.file("photos/target/a.jpg", 21).file("photos/build/b.jpg", 21);
        assert_eq!(h.paths(), Vec::<String>::new());
    }

    #[test]
    fn un_projet_tres_profond_a_la_bonne_taille() {
        let h = Home::new("profond");
        h.file("a/b/c/d/e/f/g/h/i/j/package.json", 0).file("a/b/c/d/e/f/g/h/i/j/node_modules/x/y.js", 21);
        assert_eq!(h.recs()[0].2, 21);
    }

    #[test]
    fn les_petits_dossiers_sont_regroupes_et_la_somme_reste_juste() {
        let h = Home::new("carte");
        h.file("gros/a", 45).file("petit1/b", 30).file("petit2/c", 30);
        let tree = &h.scan()["tree"];
        let kids = tree["c"].as_array().unwrap();
        assert_eq!(kids.iter().map(|k| k["n"].as_str().unwrap()).collect::<Vec<_>>(), ["autres", "gros"]);
        assert_eq!(kids.iter().map(|k| k["s"].as_u64().unwrap()).sum::<u64>(), tree["s"].as_u64().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn un_lien_vers_un_autre_dossier_n_est_ni_compte_ni_propose() {
        let h = Home::new("liens");
        h.file("ailleurs/_cacache/a", 25);
        fs::create_dir_all(h.0.join(".npm")).unwrap();
        std::os::unix::fs::symlink(h.0.join("ailleurs/_cacache"), h.0.join(".npm/_cacache")).unwrap();
        assert_eq!(h.paths(), Vec::<String>::new());
        assert_eq!(h.scan()["tree"]["s"].as_u64().unwrap() >> 20, 25);
    }

    #[cfg(unix)]
    #[test]
    fn un_fichier_a_deux_liens_physiques_est_compte_une_fois() {
        let h = Home::new("physiques");
        h.file("magasin/a", 25);
        fs::create_dir_all(h.0.join("projet")).unwrap();
        fs::hard_link(h.0.join("magasin/a"), h.0.join("projet/a")).unwrap();
        assert_eq!(h.scan()["tree"]["s"].as_u64().unwrap() >> 20, 25);
    }
}
