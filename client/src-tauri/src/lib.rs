//! Valheim Tracker (desktop app): watches the Valheim characters folder and uploads changed .fch files raw to a
//! valheim-tracker server (POST /upload?name=X, X-Token header), plus a heartbeat every 30 s for unchanged ones.
//! It never parses a save and never writes to the game folder.

mod local;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use local::{LocalHall, Mode};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_updater::UpdaterExt;
use tracker_core::store::IngestError;
use tracker_core::worlds::{list_worlds, worlds_root, WorldDir};

const TICK: Duration = Duration::from_secs(2);
const HEARTBEAT: Duration = Duration::from_secs(30);
const SERVER_INFO: Duration = Duration::from_secs(600);
const SETTLE: Duration = Duration::from_millis(700); // the game writes .fch.new, then renames

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
struct Settings {
    server: String,
    token: String,
    /// empty = detect automatically
    dir: String,
    /// characters uploaded to the server; new ones are not. `None` = settings from before this list (migrated
    /// on the first tick from `excluded`)
    included: Option<Vec<String>>,
    /// before `included`: characters NOT to sync. Only read to migrate.
    excluded: Vec<String>,
    paused: bool,
    /// world folder the My PC view shows; empty = none chosen
    world: String,
    /// "local" | "group"; empty = group when a server is set, else local
    view: String,
}

#[derive(Serialize, Clone, Default)]
struct CharState {
    name: String,
    selected: bool,
    /// idle | uploaded | rejected | unreachable | error | paused | off | elsewhere (never in the server's world)
    status: String,
    message: String,
    last_upload: Option<u64>,
    last_contact: Option<u64>,
    modified: Option<u64>,
}

struct Track {
    sig: Option<(u64, u64)>,
    /// signature of the last file handed to the local Hall
    ing: Option<(u64, u64)>,
    beat: Option<Instant>,
    st: CharState,
}

struct Inner {
    settings: Settings,
    config: PathBuf,
    tracks: HashMap<String, Track>,
    dir: Option<PathBuf>,
    candidates: Vec<String>,
    server: String, // last server check, shown in the UI
    /// the server's world: None = not asked yet (nothing is uploaded), Some(None) = the server has no world
    server_world: Option<Option<String>>,
    server_info_at: Option<Instant>,
    /// the server's release version, "dev", or "" when it is too old to say
    server_version: String,
    force: bool,
    local: LocalHall,
    worlds: Vec<String>,
    world: String,
    world_path: Option<PathBuf>,
    /// bumped by `clear_tracks` (another folder): work started for the old folder is dropped
    gen: u64,
}

type Shared = Arc<Mutex<Inner>>;

/// Locks, ignoring poison: a panic elsewhere must not take every command and the sync loop down with it.
fn lock(sh: &Shared) -> MutexGuard<'_, Inner> {
    sh.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Serialize, Clone)]
struct Status {
    settings: Settings,
    dir: String,
    dir_auto: bool,
    candidates: Vec<String>,
    server: String,
    chars: Vec<CharState>,
    hall_url: String,
    /// "local" | "group": what the Hall pane shows
    view: String,
    worlds: Vec<String>,
    world: String,
    server_world: String,
    server_version: String,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ---- finding the characters ------------------------------------------------------------------

fn char_name(p: &Path) -> Option<String> {
    let f = p.file_name()?.to_str()?;
    let stem = f.strip_suffix(".fch")?; // skips .fch.old / .fch.new
    if stem.is_empty() || stem.contains("_backup_") {
        return None;
    }
    Some(stem.to_string())
}

/// `None` = the folder could not be read (distinct from "read, no characters").
fn list_chars(dir: &Path) -> Option<Vec<(String, PathBuf)>> {
    let rd = fs::read_dir(dir).ok()?;
    let mut v: Vec<_> = rd.flatten().filter_map(|e| char_name(&e.path()).map(|n| (n, e.path()))).collect();
    v.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    Some(v)
}

fn steam_userdata(steam: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = fs::read_dir(steam.join("userdata")) {
        for e in rd.flatten() {
            out.push(e.path().join("892970").join("remote").join("characters"));
        }
    }
}

/// Folders with at least one character, most likely first (local saves, then Steam Cloud, then Proton).
fn candidates() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    let mut v: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        let ll = home.join("AppData").join("LocalLow").join("IronGate").join("Valheim");
        v.push(ll.join("characters_local"));
        v.push(ll.join("characters"));
        for base in [r"C:\Program Files (x86)\Steam", r"C:\Program Files\Steam"] {
            steam_userdata(Path::new(base), &mut v);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let sup = home.join("Library").join("Application Support");
        v.push(sup.join("unity.IronGate.Valheim").join("characters_local"));
        v.push(sup.join("unity.IronGate.Valheim").join("characters"));
        steam_userdata(&sup.join("Steam"), &mut v);
    }
    #[cfg(target_os = "linux")]
    {
        let u = home.join(".config/unity3d/IronGate/Valheim");
        v.push(u.join("characters_local"));
        v.push(u.join("characters"));
        for s in [".local/share/Steam", ".steam/steam", ".var/app/com.valvesoftware.Steam/.local/share/Steam"] {
            steam_userdata(&home.join(s), &mut v);
        }
        v.push(home.join(".local/share/Steam/steamapps/compatdata/892970/pfx/drive_c/users/steamuser/AppData/LocalLow/IronGate/Valheim/characters_local"));
    }
    // only folders with characters, each once (~/.steam/steam is often a link), the most recently played first
    let mut seen = std::collections::HashSet::new();
    let mut found: Vec<(u64, PathBuf)> = v
        .into_iter()
        .filter(|p| seen.insert(fs::canonicalize(p).unwrap_or_else(|_| p.clone())))
        .filter_map(|p| {
            let newest = list_chars(&p).unwrap_or_default().iter().filter_map(|(_, f)| sig(f)).map(|s| s.0).max()?;
            Some((newest, p))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|(_, p)| p).collect()
}

fn resolve_dir(s: &Settings, cands: &[PathBuf]) -> Option<PathBuf> {
    if !s.dir.is_empty() {
        let p = PathBuf::from(&s.dir);
        return p.is_dir().then_some(p);
    }
    cands.first().cloned()
}

/// "group" only with a server set; empty setting = group when a server is set.
fn effective_view(s: &Settings) -> &'static str {
    let has_server = !s.server.trim().is_empty();
    match s.view.as_str() {
        "local" => "local",
        _ if has_server => "group",
        _ => "local",
    }
}

fn apply_mode(g: &Inner) {
    let want = if effective_view(&g.settings) == "group" {
        Mode::Group { server: g.settings.server.trim().trim_end_matches('/').to_string() }
    } else {
        Mode::Local
    };
    if let Ok(mut m) = g.local.mode.write() {
        if *m != want {
            *m = want;
        }
    }
}

/// Lists the worlds next to the characters folder and points the Hall at the chosen one.
fn read_worlds(dir: Option<&Path>) -> Vec<WorldDir> {
    dir.and_then(worlds_root).map(|r| list_worlds(&r)).unwrap_or_default()
}

/// Cheap: no file reads, `list` comes from `read_worlds` made outside the lock.
fn refresh_worlds(g: &mut Inner, list: &[WorldDir]) {
    g.worlds = list.iter().map(|w| w.name.clone()).collect();
    let chosen = list.iter().find(|w| w.name == g.settings.world);
    g.world = chosen.map(|w| w.name.clone()).unwrap_or_default();
    let path = chosen.map(|w| w.path.clone());
    if path != g.world_path {
        g.local.hall.set_world_dir(path.clone());
        g.world_path = path;
    }
}

/// Whether the game itself runs: valheim.exe (also under Proton), valheim.x86_64 or the Mac app's Valheim.
fn game_running() -> bool {
    #[cfg(windows)]
    let out = {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console flashing up every 30 s
        std::process::Command::new("tasklist").args(["/FO", "CSV", "/NH"]).creation_flags(0x0800_0000).output()
    };
    #[cfg(not(windows))]
    let out = std::process::Command::new("ps").args(["-A", "-o", "comm="]).output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).lines().any(is_game)).unwrap_or(false)
}

/// One line of `ps -o comm=` (a name, or a path on macOS) or of `tasklist /FO CSV` ("valheim.exe","123",...).
/// Not this app ("valheim-tracker") and not a dedicated server ("valheim_server.x86_64").
fn is_game(line: &str) -> bool {
    let first = line.split(',').next().unwrap_or("").trim().trim_matches('"');
    let exe = first.rsplit(['/', '\\']).next().unwrap_or("").to_lowercase();
    exe == "valheim" || exe.starts_with("valheim.")
}

fn sig(p: &Path) -> Option<(u64, u64)> {
    let m = fs::metadata(p).ok()?;
    let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
    Some((t, m.len()))
}

// ---- talking to the tracker ------------------------------------------------------------------

fn urlenc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// (HTTP status, message); status 0 = server unreachable.
fn post(server: &str, token: &str, path: &str, body: &[u8]) -> (u16, String) {
    let agent: ureq::Agent =
        ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(15))).http_status_as_error(false).build().into();
    let url = format!("{}{}", server.trim().trim_end_matches('/'), path);
    let req = agent.post(&url).header("X-Token", token).header("Content-Type", "application/octet-stream");
    let msg = |text: String| {
        serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
            .unwrap_or(text)
    };
    match req.send(body) {
        Ok(r) if r.status().is_success() => (r.status().as_u16(), String::new()),
        Ok(r) => (r.status().as_u16(), msg(r.into_body().read_to_string().unwrap_or_default())),
        Err(e) => (0, e.to_string()),
    }
}

/// (HTTP status, body); status 0 = server unreachable.
fn get(server: &str, path: &str) -> (u16, String) {
    let agent: ureq::Agent =
        ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(15))).http_status_as_error(false).build().into();
    match agent.get(&format!("{}{}", server.trim().trim_end_matches('/'), path)).call() {
        Ok(r) => (r.status().as_u16(), r.into_body().read_to_string().unwrap_or_default()),
        Err(e) => (0, e.to_string()),
    }
}

/// The server's world name (`Some(None)`: it has none) and version; `None` when it cannot be reached.
fn server_info(server: &str) -> Option<(Option<String>, String)> {
    let (code, body) = get(server, "/api/world");
    if code != 200 {
        return None;
    }
    let w: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let name = w["name"].as_str().filter(|n| !n.is_empty()).map(str::to_string);
    let (code, body) = get(server, "/api/version");
    let v: serde_json::Value = if code == 200 { serde_json::from_str(&body).unwrap_or_default() } else { Default::default() };
    Some((name, v["version"].as_str().unwrap_or_default().to_string()))
}

/// Why a character stays on this PC: its save does not name the server's world. `None` = upload it
/// (no world on the server, or not ingested yet: checked again after the ingest).
fn elsewhere(local: &LocalHall, server_world: &Option<Option<String>>, name: &str) -> Option<String> {
    let w = server_world.as_ref()?.as_ref()?;
    let ws = local.hall.store().worlds(name)?;
    (!ws.iter().any(|x| x.eq_ignore_ascii_case(w))).then(|| format!("never been in {w}, the server's world"))
}

fn check_server(s: &Settings) -> String {
    if s.server.trim().is_empty() || s.token.is_empty() {
        return "Enter the server address and token.".into();
    }
    // a heartbeat for a name nobody has: 404 means the token was accepted
    match post(&s.server, &s.token, "/heartbeat?name=__probe__", &[]) {
        (404, _) | (200, _) => "Connected: server reachable, token accepted.".into(),
        (403, _) => "The server rejects this token.".into(),
        (0, e) => format!("Cannot reach the server ({e})."),
        (c, m) => format!("Unexpected answer from the server: {c} {m}"),
    }
}

// ---- the sync loop ---------------------------------------------------------------------------

/// Whether the character is uploaded to the server (ticked under Warriors).
fn included(s: &Settings, name: &str) -> bool {
    s.included.as_ref().is_some_and(|v| v.iter().any(|x| x == name))
}

fn sync_once(sh: &Shared) {
    let (mut settings, force, gen) = {
        let mut g = lock(sh);
        let f = g.force;
        g.force = false;
        (g.settings.clone(), f, g.gen)
    };
    let cands = candidates();
    let dir = resolve_dir(&settings, &cands);
    // None = could not read the folder: keep everything this tick, remove nothing
    let listing = dir.as_deref().and_then(list_chars);
    let files = listing.clone().unwrap_or_default();
    let world_list = read_worlds(dir.as_deref());
    let mut to_remove: Vec<String> = Vec::new();
    let local = lock(sh).local.clone();
    {
        let mut g = lock(sh);
        if g.gen != gen {
            return; // the folder changed while this tick was listing the old one
        }
        g.candidates = cands.iter().map(|p| p.display().to_string()).collect();
        g.dir = dir.clone();
        if listing.is_some() {
            g.tracks.retain(|k, _| {
                let keep = files.iter().any(|(n, _)| n == k);
                if !keep && !settings.paused {
                    to_remove.push(k.clone()); // the file is gone
                }
                keep
            });
        }
        if g.settings.included.is_none() && listing.is_some() {
            // settings from before opt-in: keep uploading what was uploaded, and keep showing the newest world
            let g = &mut *g;
            g.settings.included =
                Some(files.iter().map(|(n, _)| n.clone()).filter(|n| !g.settings.excluded.contains(n)).collect());
            g.settings.excluded.clear();
            if g.settings.world.is_empty() {
                g.settings.world = world_list.first().map(|w| w.name.clone()).unwrap_or_default();
            }
            let _ = save(g);
            settings = g.settings.clone();
        }
        refresh_worlds(&mut g, &world_list);
        apply_mode(&g);
        for (n, p) in &files {
            let t = g.tracks.entry(n.clone()).or_insert_with(|| Track {
                sig: None,
                ing: None,
                beat: None,
                st: CharState { name: n.clone(), status: "idle".into(), ..Default::default() },
            });
            t.st.selected = included(&settings, n);
            t.st.modified = sig(p).map(|s| s.0 / 1000);
            if force {
                t.sig = None;
                t.ing = None;
            }
            if !t.st.selected {
                // still in the My PC view; only the upload is off
                t.st.status = "off".into();
                t.st.message.clear();
                t.sig = None;
            }
            if t.st.selected && settings.paused {
                t.st.status = "paused".into();
            } else if t.st.selected && (t.st.status == "off" || t.st.status == "paused") {
                t.st.status = "idle".into();
            }
        }
    }
    for n in &to_remove {
        local.hall.store().remove(n);
    }
    if settings.paused {
        return;
    }
    if listing.is_some() {
        reconcile(&local, &files);
    }
    let has_server = !settings.server.trim().is_empty() && !settings.token.is_empty();
    let due = has_server && {
        let g = lock(sh);
        g.server_world.is_none() || g.server_info_at.is_none_or(|t| t.elapsed() >= SERVER_INFO)
    };
    if due {
        let info = server_info(&settings.server);
        let mut g = lock(sh);
        g.server_info_at = Some(Instant::now());
        if let Some((w, v)) = info {
            g.server_world = Some(w);
            g.server_version = v;
        }
    }
    let server_world = lock(sh).server_world.clone();
    // shortcut: the played character is the most recently saved one, so after switching characters the old one
    // stays online until the game first saves the new one; reading the game's log would tell exactly
    let newest = files
        .iter()
        .filter(|(n, _)| included(&settings, n))
        .max_by_key(|(_, p)| sig(p).map(|s| s.0))
        .map(|(n, _)| n.clone());
    let mut running = None; // checked at most once a tick, and only when a heartbeat is due
    for (name, path) in files {
        let (selected, prev, ing, beat) = {
            let g = lock(sh);
            if g.gen != gen {
                return;
            }
            let Some(t) = g.tracks.get(&name) else { continue };
            (t.st.selected, t.sig, t.ing, t.beat)
        };
        let s = sig(&path);
        let q = urlenc(&name);
        // the save's time as "last seen": the server counts a character online only without it
        let seen = s.map_or(String::new(), |s| format!("&seen={}", s.0 / 1000));
        let need_ing = s.is_none() || s != ing;
        let mut need_up = selected && has_server && (s.is_none() || s != prev);
        if need_up && server_world.is_none() {
            // the server's world is unknown (unreachable): upload nothing rather than a solo character
            need_up = false;
            let mut g = lock(sh);
            if let Some(t) = g.tracks.get_mut(&name) {
                t.st.status = "unreachable".into();
                t.st.message = "cannot ask the server for its world".into();
            }
        }
        if need_up && !need_ing {
            if let Some(m) = elsewhere(&local, &server_world, &name) {
                let mut g = lock(sh);
                if let Some(t) = g.tracks.get_mut(&name) {
                    t.st.status = "elsewhere".into();
                    t.st.message = m;
                }
                continue;
            }
        }
        if !need_ing && !need_up {
            if selected && has_server && beat.map_or(true, |b| b.elapsed() >= HEARTBEAT) {
                let playing = newest.as_ref() == Some(&name) && *running.get_or_insert_with(game_running);
                let seen = if playing { "" } else { &seen };
                let (code, m) = post(&settings.server, &settings.token, &format!("/heartbeat?name={q}{seen}"), &[]);
                let mut g = lock(sh);
                let Some(t) = g.tracks.get_mut(&name) else { continue };
                match code {
                    200 => {
                        t.beat = Some(Instant::now());
                        t.st.last_contact = Some(now());
                    }
                    404 => t.sig = None, // server forgot it or analyses differently now: upload again
                    0 => {
                        t.st.status = "unreachable".into();
                        t.st.message = m;
                    }
                    _ => {
                        t.beat = Some(Instant::now());
                        t.st.status = "error".into();
                        t.st.message = format!("{code} {m}");
                    }
                }
            }
            continue;
        }
        // a file written in the last moments may still be mid-save; an older one is read at once (fast start)
        let fresh = s.map_or(true, |(t, _)| (now() * 1000).saturating_sub(t) < 5000);
        if fresh {
            thread::sleep(SETTLE);
        }
        if fresh && sig(&path) != s {
            continue; // still being written
        }
        let body = match fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                let mut g = lock(sh);
                let Some(t) = g.tracks.get_mut(&name) else { continue };
                t.st.status = "error".into();
                t.st.message = format!("cannot read the file: {e}");
                continue;
            }
        };
        if need_ing {
            // the file's mtime is "last seen", so a character is online while its file changed recently
            let at = s.map_or(0.0, |s| s.0 as f64 / 1000.0);
            // only for the current folder; re-checked after, as the folder can change during the ingest
            let current = |g: &Inner| g.gen == gen && g.tracks.contains_key(&name);
            if !current(&lock(sh)) {
                return;
            }
            let r = local.hall.store().ingest(&name, &body, at);
            let mut g = lock(sh);
            if !current(&g) {
                drop(g);
                local.hall.store().remove(&name);
                return;
            }
            let Some(t) = g.tracks.get_mut(&name) else { continue };
            t.ing = s; // a bad file is retried when it changes
            if !has_server || !selected {
                match r {
                    Ok(()) => {
                        if t.st.status == "rejected" || t.st.status == "error" {
                            t.st.status = "idle".into();
                        }
                        t.st.message.clear();
                    }
                    Err(IngestError::Bad(m)) => {
                        t.st.status = "rejected".into();
                        t.st.message = m;
                    }
                }
            }
        }
        if !need_up {
            continue;
        }
        if let Some(m) = elsewhere(&local, &server_world, &name) {
            let mut g = lock(sh);
            let Some(t) = g.tracks.get_mut(&name) else { continue };
            t.st.status = "elsewhere".into();
            t.st.message = m;
            continue;
        }
        let (code, m) = post(&settings.server, &settings.token, &format!("/upload?name={q}{seen}"), &body);
        let mut g = lock(sh);
        let Some(t) = g.tracks.get_mut(&name) else { continue };
        match code {
            200 => {
                t.sig = s;
                t.beat = Some(Instant::now());
                t.st.status = "uploaded".into();
                t.st.message.clear();
                t.st.last_upload = Some(now());
                t.st.last_contact = Some(now());
            }
            400 => {
                t.sig = s; // skip until the file changes
                t.beat = Some(Instant::now());
                t.st.status = "rejected".into();
                t.st.message = m;
            }
            0 => {
                t.st.status = "unreachable".into();
                t.st.message = m;
            }
            403 => {
                t.st.status = "error".into();
                t.st.message = "the server rejects the token".into();
            }
            _ => {
                t.st.status = "error".into();
                t.st.message = format!("{code} {m}");
            }
        }
    }
}

/// Removes from the local Hall every character that is not a file of the folder just listed: catches what the
/// track diffing cannot see (files gone while the app was closed or paused, a folder change racing a tick).
fn reconcile(local: &LocalHall, files: &[(String, PathBuf)]) {
    let store = local.hall.store();
    for n in store.names() {
        if !files.iter().any(|(f, _)| *f == n) {
            store.remove(&n);
        }
    }
}

fn status(sh: &Shared) -> Status {
    let g = lock(sh);
    let mut chars: Vec<CharState> = g.tracks.values().map(|t| t.st.clone()).collect();
    chars.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Status {
        settings: g.settings.clone(),
        dir: g.dir.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
        dir_auto: g.settings.dir.is_empty(),
        candidates: g.candidates.clone(),
        server: g.server.clone(),
        chars,
        hall_url: g.local.url(),
        view: effective_view(&g.settings).to_string(),
        worlds: g.worlds.clone(),
        world: g.world.clone(),
        server_world: g.server_world.clone().flatten().unwrap_or_default(),
        server_version: g.server_version.clone(),
    }
}

/// Forgets every track and the characters the local Hall got from them (another folder is coming).
/// Returns the names to remove from the store, to be removed after the lock is dropped.
fn clear_tracks(g: &mut Inner) -> Vec<String> {
    let names = if g.settings.paused { Vec::new() } else { g.tracks.keys().cloned().collect() };
    g.tracks.clear();
    g.gen += 1;
    names
}

fn remove_chars(local: &LocalHall, names: &[String]) {
    for n in names {
        local.hall.store().remove(n);
    }
}

fn save(g: &Inner) -> Result<(), String> {
    if let Some(p) = g.config.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    fs::write(&g.config, serde_json::to_vec_pretty(&g.settings).unwrap()).map_err(|e| e.to_string())
}

// ---- commands for the window -----------------------------------------------------------------

#[tauri::command]
fn get_status(sh: State<Shared>) -> Status {
    status(&sh)
}

#[tauri::command]
async fn save_server(server: String, token: String, sh: State<'_, Shared>) -> Result<Status, String> {
    let s = {
        let mut g = lock(&sh);
        g.settings.server = server.trim().trim_end_matches('/').to_string();
        g.settings.token = token.trim().to_string();
        g.force = true;
        g.server_world = None; // another server: ask it for its world before uploading anything
        g.server_version.clear();
        apply_mode(&g);
        save(&g)?;
        g.settings.clone()
    };
    let msg = check_server(&s);
    lock(&sh).server = msg;
    Ok(status(&sh))
}

#[tauri::command]
async fn test_server(sh: State<'_, Shared>) -> Result<Status, String> {
    let s = lock(&sh).settings.clone();
    let msg = check_server(&s);
    lock(&sh).server = msg;
    Ok(status(&sh))
}

#[tauri::command]
fn set_selected(name: String, on: bool, sh: State<Shared>) -> Result<Status, String> {
    {
        let mut g = lock(&sh);
        let v = g.settings.included.get_or_insert_with(Vec::new);
        v.retain(|n| n != &name);
        if on {
            v.push(name);
        }
        save(&g)?;
    }
    Ok(status(&sh))
}

#[tauri::command]
fn set_paused(paused: bool, sh: State<Shared>) -> Result<Status, String> {
    {
        let mut g = lock(&sh);
        g.settings.paused = paused;
        save(&g)?;
    }
    Ok(status(&sh))
}

#[tauri::command]
fn hall_url(sh: State<Shared>) -> String {
    lock(&sh).local.url()
}

#[tauri::command]
fn set_view(view: String, sh: State<Shared>) -> Result<Status, String> {
    {
        let mut g = lock(&sh);
        let has_server = !g.settings.server.trim().is_empty();
        g.settings.view = if view == "group" && has_server { "group".into() } else if view == "group" { String::new() } else { "local".into() };
        apply_mode(&g);
        save(&g)?;
    }
    Ok(status(&sh))
}

#[tauri::command]
fn set_world(name: String, sh: State<Shared>) -> Result<Status, String> {
    let dir = lock(&sh).dir.clone();
    let list = read_worlds(dir.as_deref());
    {
        let mut g = lock(&sh);
        g.settings.world = name;
        refresh_worlds(&mut g, &list);
        save(&g)?;
    }
    Ok(status(&sh))
}

#[tauri::command]
fn sync_now(sh: State<Shared>) {
    lock(&sh).force = true;
}

#[tauri::command]
fn set_dir(dir: String, sh: State<Shared>) -> Result<Status, String> {
    let (local, gone, saved) = {
        let mut g = lock(&sh);
        g.settings.dir = dir;
        let gone = clear_tracks(&mut g);
        (g.local.clone(), gone, save(&g))
    };
    remove_chars(&local, &gone);
    saved?;
    Ok(status(&sh))
}

#[tauri::command]
async fn pick_dir(app: AppHandle, sh: State<'_, Shared>) -> Result<Status, String> {
    let start = lock(&sh).dir.clone();
    let mut d = app.dialog().file().set_title("Choose the Valheim characters folder");
    if let Some(s) = start {
        d = d.set_directory(s);
    }
    if let Some(p) = d.blocking_pick_folder() {
        let p = p.into_path().map_err(|e| e.to_string())?;
        let (local, gone, saved) = {
            let mut g = lock(&sh);
            g.settings.dir = p.display().to_string();
            let gone = clear_tracks(&mut g);
            (g.local.clone(), gone, save(&g))
        };
        remove_chars(&local, &gone);
        saved?;
    }
    Ok(status(&sh))
}

#[tauri::command]
fn get_autostart(app: AppHandle) -> bool {
    app.autolaunch().is_enabled().unwrap_or(false)
}

#[tauri::command]
fn set_autostart(on: bool, app: AppHandle) -> Result<bool, String> {
    let a = app.autolaunch();
    if on { a.enable() } else { a.disable() }.map_err(|e| e.to_string())?;
    a.is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
fn open_hall(app: AppHandle, sh: State<Shared>) -> Result<(), String> {
    let url = lock(&sh).settings.server.clone();
    if url.is_empty() {
        return Err("no server set".into());
    }
    app.opener().open_url(url, None::<&str>).map_err(|e| e.to_string())
}

// ---- self-update (signed releases on GitHub, see plugins.updater in tauri.conf.json) --------------

#[derive(Serialize, Clone)]
struct UpdateInfo {
    current: String,
    /// newest version if it is newer than the running one
    available: Option<String>,
    /// a local build (dev or `tauri build` here): never checks for or installs updates
    local: bool,
}

/// Local builds keep tauri.conf.json's placeholder version; CI stamps the release version into it.
fn local_build(app: &AppHandle) -> bool {
    app.package_info().version.to_string() == "0.1.0"
}

#[tauri::command]
async fn check_update(app: AppHandle) -> Result<UpdateInfo, String> {
    let current = app.package_info().version.to_string();
    if local_build(&app) {
        return Ok(UpdateInfo { current, available: None, local: true });
    }
    let u = app.updater().map_err(|e| e.to_string())?.check().await.map_err(|e| e.to_string())?;
    Ok(UpdateInfo { current, available: u.map(|u| u.version), local: false })
}

#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    if local_build(&app) {
        return Err("local build: updates are off".into());
    }
    let u = app.updater().map_err(|e| e.to_string())?.check().await.map_err(|e| e.to_string())?;
    let Some(u) = u else { return Ok(()) };
    u.download_and_install(|_, _| {}, || {}).await.map_err(|e| e.to_string())?;
    app.restart()
}

/// The window may only show the app's own pages and, in its iframe, the local Hall.
fn allowed_nav(url: &tauri::Url, hall_port: Option<u16>, dev: Option<&tauri::Url>) -> bool {
    let host = url.host_str().unwrap_or("");
    match url.scheme() {
        "tauri" => true,
        "about" => true,
        "http" | "https" if host == "tauri.localhost" => true,
        "http" if host == "127.0.0.1" && hall_port.is_some() && url.port() == hall_port => true,
        _ => dev.is_some_and(|d| d.origin() == url.origin()),
    }
}

fn nav_guard<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("nav-guard")
        .on_navigation(|webview, url| {
            let app = webview.app_handle();
            let port = app.try_state::<Shared>().map(|sh| lock(&sh).local.port);
            let dev = if cfg!(debug_assertions) { app.config().build.dev_url.clone() } else { None };
            let ok = allowed_nav(url, port, dev.as_ref());
            if !ok {
                eprintln!("blocked navigation to {url}");
            }
            ok
        })
        .build()
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, None))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(nav_guard())
        .setup(|app| {
            let config = app.path().app_config_dir()?.join("settings.json");
            // a first start ticks no character and chooses no world
            let settings: Settings = fs::read(&config)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_else(|| Settings { included: Some(Vec::new()), ..Default::default() });
            let data = app.path().app_data_dir()?;
            // everything in it is derived from the save files and re-ingested on the first tick (`ing` starts
            // empty): starting from nothing drops characters whose files went away while the app was closed
            let state = data.join("local-state");
            let _ = fs::remove_dir_all(&state);
            let port_file = data.join("hall-port");
            let preferred = fs::read_to_string(&port_file).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
            let local = local::start(state, preferred)?;
            if local.port != preferred {
                let _ = fs::write(&port_file, local.port.to_string());
            }
            let sh: Shared = Arc::new(Mutex::new(Inner {
                settings,
                config,
                tracks: HashMap::new(),
                dir: None,
                candidates: Vec::new(),
                server: String::new(),
                server_world: None,
                server_info_at: None,
                server_version: String::new(),
                force: false,
                local,
                worlds: Vec::new(),
                world: String::new(),
                world_path: None,
                gen: 0,
            }));
            apply_mode(&lock(&sh));
            app.manage(sh.clone());
            let handle = app.handle().clone();
            {
                let sh = sh.clone();
                thread::spawn(move || {
                    let s = lock(&sh).settings.clone();
                    let msg = check_server(&s);
                    lock(&sh).server = msg;
                });
            }
            thread::spawn(move || loop {
                sync_once(&sh);
                let local = lock(&sh).local.clone();
                local.hall.set_loading(false);
                let _ = handle.emit("status", status(&sh));
                thread::sleep(TICK);
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_status, save_server, test_server, set_selected, set_paused, sync_now, set_dir, pick_dir,
            get_autostart, set_autostart, open_hall, hall_url, set_view, set_world, check_update, install_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running the app");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(char_name(Path::new("/x/Roota.fch")).as_deref(), Some("Roota"));
        assert_eq!(char_name(Path::new("/x/roota.fch.old")), None);
        assert_eq!(char_name(Path::new("/x/roota_backup_auto-20261124.fch")), None);
        assert_eq!(char_name(Path::new("/x/notes.txt")), None);
    }

    #[test]
    fn game_process() {
        for l in ["valheim.x86_64", "valheim.exe", "/Applications/Valheim.app/Contents/MacOS/Valheim", r#""valheim.exe","4242","Console","1","812.000 K""#] {
            assert!(is_game(l), "{l}");
        }
        for l in ["valheim-tracker", "valheim_server.x86_64", "Valheim Tracker", "bash", "", r#""steam.exe","1","Console","1","1 K""#] {
            assert!(!is_game(l), "{l}");
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("vts-sync-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn shared(tag: &str, chars: &Path) -> Shared {
        let base = tmp(tag);
        Arc::new(Mutex::new(Inner {
            settings: Settings { dir: chars.display().to_string(), ..Default::default() },
            config: base.join("cfg").join("settings.json"),
            tracks: HashMap::new(),
            dir: None,
            candidates: Vec::new(),
            server: String::new(),
            server_world: None,
            server_info_at: None,
            server_version: String::new(),
            force: false,
            local: local::start(base.join("state"), 0).unwrap(),
            worlds: Vec::new(),
            world: String::new(),
            world_path: None,
            gen: 0,
        }))
    }

    #[test]
    fn only_characters_seen_in_the_servers_world_are_uploaded() {
        let lh = local::start(tmp("elsewhere"), 0).unwrap();
        let save = local::support::FchBuilder::new(47).dict(0, "worlds", "Solo", 3.0).build();
        lh.hall.store().ingest("A", &save, 0.0).unwrap();
        let w = |n: &str| Some(Some(n.to_string()));
        assert!(elsewhere(&lh, &w("Midgard"), "A").is_some_and(|m| m.contains("Midgard")));
        assert_eq!(elsewhere(&lh, &w("SOLO"), "A"), None);
        assert_eq!(elsewhere(&lh, &Some(None), "A"), None); // the server has no world: upload
        assert_eq!(elsewhere(&lh, &w("Midgard"), "B"), None); // not ingested yet: checked after the ingest
    }

    fn folder(tag: &str, names: &[&str]) -> PathBuf {
        let d = tmp(tag);
        for n in names {
            fs::write(d.join(format!("{n}.fch")), local::support::FchBuilder::new(47).build()).unwrap();
        }
        d
    }

    fn stored(sh: &Shared) -> Vec<String> {
        lock(sh).local.hall.store().names()
    }

    fn change_folder(sh: &Shared, dir: &Path) {
        let (local, gone) = {
            let mut g = lock(sh);
            g.settings.dir = dir.display().to_string();
            (g.local.clone(), clear_tracks(&mut g))
        };
        remove_chars(&local, &gone);
    }

    #[test]
    fn folder_change_during_a_tick_does_not_panic_or_leave_ghosts() {
        let a = folder("a", &["A1", "A2"]);
        let b = folder("b", &["B1"]);
        let sh = shared("mid", &a);
        // the first tick settles 700 ms per character: change the folder while it waits on A1
        let t = {
            let sh = sh.clone();
            thread::spawn(move || sync_once(&sh))
        };
        thread::sleep(Duration::from_millis(300));
        change_folder(&sh, &b);
        t.join().expect("sync_once panicked");
        assert!(!sh.is_poisoned());
        assert!(stored(&sh).iter().all(|n| n.starts_with('B')), "{:?}", stored(&sh));
        sync_once(&sh);
        assert_eq!(stored(&sh), vec!["B1".to_string()]);
        assert_eq!(lock(&sh).tracks.keys().collect::<Vec<_>>(), vec!["B1"]);
    }

    #[test]
    fn uploads_are_opt_in_and_old_settings_keep_theirs() {
        let a = folder("optin", &["A1", "A2"]);
        // settings from before opt-in: what was not excluded stays ticked
        let sh = shared("optin-old", &a);
        lock(&sh).settings.excluded = vec!["A2".into()];
        sync_once(&sh);
        assert_eq!(lock(&sh).settings.included, Some(vec!["A1".to_string()]));
        assert!(lock(&sh).settings.excluded.is_empty());
        // a first start: nothing ticked, everyone still in the My PC view
        let sh = shared("optin-new", &a);
        lock(&sh).settings.included = Some(Vec::new());
        sync_once(&sh);
        assert!(lock(&sh).tracks.values().all(|t| !t.st.selected));
        assert_eq!(stored(&sh), vec!["A1".to_string(), "A2".to_string()]);
    }

    #[test]
    fn ticks_reconcile_the_local_hall_with_the_folder() {
        let a = folder("ra", &["A1", "A2"]);
        let sh = shared("rec", &a);
        sync_once(&sh);
        assert_eq!(stored(&sh), vec!["A1".to_string(), "A2".to_string()]);
        // cleared between ticks, the removal lost (e.g. a save error): the next tick still drops them
        let empty = tmp("rempty");
        {
            let mut g = lock(&sh);
            g.settings.dir = empty.display().to_string();
            clear_tracks(&mut g);
        }
        sync_once(&sh);
        assert!(stored(&sh).is_empty());
        // a file deleted while the app was closed (store has it, no track): gone after one tick
        change_folder(&sh, &a);
        sync_once(&sh);
        fs::remove_file(a.join("A2.fch")).unwrap();
        lock(&sh).tracks.clear();
        sync_once(&sh);
        assert_eq!(stored(&sh), vec!["A1".to_string()]);
        // an unticked character is only not uploaded: it stays in the My PC view
        lock(&sh).settings.included = Some(Vec::new());
        sync_once(&sh);
        assert_eq!(stored(&sh), vec!["A1".to_string()]);
        assert!(!lock(&sh).tracks["A1"].st.selected);
    }

    #[test]
    fn navigation_is_limited_to_the_app_and_the_local_hall() {
        let u = |s: &str| tauri::Url::parse(s).unwrap();
        let dev = u("http://localhost:1430/");
        for ok in ["tauri://localhost/index.html", "http://tauri.localhost/", "https://tauri.localhost/x", "about:blank", "http://127.0.0.1:4242/#map"] {
            assert!(allowed_nav(&u(ok), Some(4242), None), "{ok}");
        }
        assert!(allowed_nav(&u("http://localhost:1430/index.html"), Some(4242), Some(&dev)));
        for bad in ["https://evil.example/", "http://127.0.0.1:4243/", "http://localhost:1430/", "file:///etc/passwd"] {
            assert!(!allowed_nav(&u(bad), Some(4242), None), "{bad}");
        }
        assert!(!allowed_nav(&u("http://127.0.0.1:4242/"), None, None));
    }

    #[test]
    fn encodes_names() {
        assert_eq!(urlenc("Ragnar Lodbrok"), "Ragnar%20Lodbrok");
        assert_eq!(urlenc("a.b-c_d"), "a.b-c_d");
        assert_eq!(urlenc("Jörg"), "J%C3%B6rg");
    }
}
