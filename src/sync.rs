use crate::anticheat::sha256_file;
use crate::config::{
    app_data_dir, find_local_shared_ui_dir, mods_dir, pc_manifest_cache_path, set_pc_manifest, ui_cache_dir, ui_manifest_cache_path,
    LauncherConfig, NEWS_URL,
};
use std::collections::HashSet;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Hay una sync corriendo (impide dos syncs simultaneas pisandose archivos)
static SYNC_RUNNING: AtomicBool = AtomicBool::new(false);
/// GTA SA esta corriendo: no reemplazar bin\ (arp_client.dll / arp_bootstrap.exe) en caliente
pub static GAME_RUNNING: AtomicBool = AtomicBool::new(false);
/// El manifest publica un launcher mas nuevo que este (hay que actualizar)
pub static LAUNCHER_OUTDATED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize)]
pub struct LauncherUpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub url: String,
    pub sha256: String,
    pub available: bool,
}

static LAUNCHER_UPDATE_INFO: std::sync::Mutex<Option<LauncherUpdateInfo>> = std::sync::Mutex::new(None);

pub fn latest_launcher_update() -> Option<LauncherUpdateInfo> {
    LAUNCHER_UPDATE_INFO.lock().ok().and_then(|g| g.clone())
}

pub fn is_syncing() -> bool {
    SYNC_RUNNING.load(Ordering::SeqCst)
}

fn version_parts(v: &str) -> Vec<u32> {
    v.trim().split('.').map(|p| p.parse().unwrap_or(0)).collect()
}
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize)]
pub struct SyncProgress {
    pub stage: String,
    pub percent: u8,
    pub detail: String,
    pub done: bool,
    pub ok: bool,
    /// Algun archivo de la UI compartida cambio (hay que recargar los overlays)
    pub ui_updated: bool,
}

impl SyncProgress {
    fn step(stage: &str, percent: u8, detail: String) -> Self {
        Self {
            stage: stage.into(),
            percent,
            detail,
            done: false,
            ok: true,
            ui_updated: false,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum UiFileEntry {
    Name(String),
    Obj(ManifestFile),
}

#[derive(Debug, Deserialize)]
struct UiManifest {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    files: Vec<UiFileEntry>,
    /// sha256 de launcher.html (va aparte: Android espera `files` como lista de nombres)
    #[serde(default)]
    launcher_sha256: String,
}

#[derive(Debug, Deserialize)]
struct PcManifest {
    #[serde(default)]
    version: String,
    #[serde(default)]
    launcher_version: String,
    #[serde(default)]
    launcher_url: String,
    #[serde(default)]
    launcher_sha256: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    files: Vec<ManifestFile>,
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    path: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    target: String, // "ui" | "bin" | "mods"
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(6))
        .timeout_read(Duration::from_secs(20))
        .build()
}

/// Error de red en castellano (sin URLs ni detalles internos de la libreria)
fn net_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, _) => format!("el servidor de descargas respondió con error {}", code),
        ureq::Error::Transport(t) => match t.kind() {
            ureq::ErrorKind::Dns => "sin conexión a internet (no se encuentra el servidor de descargas)".into(),
            ureq::ErrorKind::ConnectionFailed => {
                "no se pudo conectar al servidor de descargas (caído o bloqueado por firewall/antivirus)".into()
            }
            ureq::ErrorKind::Io => "la conexión se cortó o tardó demasiado".into(),
            _ => format!("error de red ({})", t.kind()),
        },
    }
}

/// Pide un manifest al servidor en el momento, sin caches intermedias
fn fetch_fresh(agent: &ureq::Agent, url: &str) -> Result<ureq::Response, ureq::Error> {
    agent
        .get(url)
        .set("Cache-Control", "no-cache, no-store, must-revalidate")
        .set("Pragma", "no-cache")
        .call()
}

/// Novedades del servidor. Devuelve (json, es_copia_guardada); None si no hay red ni copia.
pub fn fetch_news() -> Option<(serde_json::Value, bool)> {
    const MAX_NEWS_BYTES: u64 = 256 * 1024;
    let parse = |raw: &str| {
        serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .filter(|v| v.get("schema").and_then(|s| s.as_u64()) == Some(1) && v.get("items").is_some_and(|i| i.is_array()))
    };
    let cache = app_data_dir().join("news.json");
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).build();
    let fetched = agent.get(NEWS_URL).call().ok().and_then(|r| {
        let mut raw = String::new();
        std::io::Read::read_to_string(&mut std::io::Read::take(r.into_reader(), MAX_NEWS_BYTES), &mut raw).ok()?;
        Some(raw)
    });
    if let Some(raw) = fetched {
        if let Some(v) = parse(&raw) {
            let tmp = unique_tmp(&cache);
            if std::fs::write(&tmp, raw.as_bytes()).is_ok() && std::fs::rename(&tmp, &cache).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            return Some((v, false));
        }
    }
    let raw = std::fs::read_to_string(&cache).ok()?;
    parse(&raw).map(|v| (v, true))
}

/// Temporal con nombre unico junto al destino (dos procesos/hilos nunca comparten el mismo)
fn unique_tmp(dest: &Path) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let name = dest
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    dest.with_file_name(format!(".{}.{}.{}.arp_tmp", name, std::process::id(), n))
}

/// Copia los archivos de SERVIDOR/interfaz-compartida local hacia %LOCALAPPDATA%\ArgentinaRP\ui si faltan o cambiaron
pub fn seed_local_ui_if_present() -> usize {
    let src = match find_local_shared_ui_dir() {
        Some(p) => p,
        None => return 0,
    };
    let dst = ui_cache_dir();
    let mut copied = 0usize;
    if let Ok(entries) = std::fs::read_dir(&src) {
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let target = dst.join(entry.file_name());
            let should_copy = match (sha256_file(&p), sha256_file(&target)) {
                (Ok(h1), Ok(h2)) => !h1.eq_ignore_ascii_case(&h2),
                (Ok(_), Err(_)) => true,
                _ => false,
            };
            if should_copy {
                let tmp = unique_tmp(&target);
                if std::fs::copy(&p, &tmp).is_ok() && std::fs::rename(&tmp, &target).is_ok() {
                    copied += 1;
                } else {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        }
    }
    copied
}

fn sanitize_rel_path(rel: &str) -> Option<String> {
    let clean = rel.replace('\\', "/");
    if clean.is_empty() || clean.starts_with('/') || clean.contains("..") || clean.contains(':') {
        return None;
    }
    Some(clean)
}

fn file_label(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
}

fn download_if_needed(
    agent: &ureq::Agent,
    url: &str,
    dest: &Path,
    expected_sha256: &str,
    force_download: bool,
) -> Result<bool, String> {
    if !force_download && !expected_sha256.is_empty() && dest.exists() {
        if let Ok(local) = sha256_file(dest) {
            if local.eq_ignore_ascii_case(expected_sha256) {
                return Ok(false);
            }
        }
    }
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("{}: {}", file_label(dest), net_error(e)))?;
    let mut reader = resp.into_reader();
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes)
        .map_err(|_| format!("{}: la descarga se cortó a mitad", file_label(dest)))?;

    let tmp = unique_tmp(dest);
    std::fs::write(&tmp, &bytes).map_err(|e| {
        format!("{}: no se pudo guardar, revisá el espacio en disco y el antivirus ({})", file_label(dest), e)
    })?;

    if !expected_sha256.is_empty() {
        let got = sha256_file(&tmp)?;
        if !got.eq_ignore_ascii_case(expected_sha256) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "{}: la descarga llegó dañada (no coincide la verificación SHA-256)",
                file_label(dest)
            ));
        }
    }
    if dest.exists() {
        if let (Ok(h_old), Ok(h_new)) = (sha256_file(dest), sha256_file(&tmp)) {
            if h_old.eq_ignore_ascii_case(&h_new) {
                let _ = std::fs::remove_file(&tmp);
                return Ok(false);
            }
        }
    }
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: no se pudo reemplazar, cerrá el juego y reintentá ({})", file_label(dest), e));
    }
    Ok(true)
}

/// Borra de `dir` (recursivo, max 4 niveles) los archivos que no estan en `keep`
/// (rutas relativas a `root`, en minusculas con '/') y las carpetas que quedan vacias.
fn prune_unlisted(root: &Path, dir: &Path, keep: &HashSet<String>, depth: usize) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            prune_unlisted(root, &p, keep, depth + 1);
            let _ = std::fs::remove_dir(&p); // solo si quedo vacia
            continue;
        }
        let rel = p
            .strip_prefix(root)
            .map(|r| r.to_string_lossy().replace('\\', "/").to_ascii_lowercase())
            .unwrap_or_default();
        if !rel.is_empty() && !keep.contains(&rel) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

struct SyncGuard;
impl Drop for SyncGuard {
    fn drop(&mut self) {
        SYNC_RUNNING.store(false, Ordering::SeqCst);
    }
}

/// `verify_all` (boton Jugar): baja y compara tambien los archivos de la UI que no traen sha256
pub fn sync_all<F: Fn(SyncProgress)>(cfg: &LauncherConfig, verify_all: bool, on_progress: F) {
    if SYNC_RUNNING.swap(true, Ordering::SeqCst) {
        on_progress(SyncProgress::step(
            "busy",
            0,
            "Ya hay una sincronizacion en curso...".into(),
        ));
        return;
    }
    let _guard = SyncGuard;

    on_progress(SyncProgress::step(
        "ui",
        5,
        "Verificando interfaz HTML compartida...".into(),
    ));

    let mut errors: Vec<String> = Vec::new();
    let mut pending_bin = 0usize;

    // 1. Seed local inmediato (garantiza que la UI funcione incluso offline o en desarrollo)
    let seeded = seed_local_ui_if_present();

    let agent = http_agent();
    let mut updated_count = seeded;
    let mut ui_updated = seeded > 0;

    // 2. Sincronizar UI compartida desde vps3 (ui/manifest.json: soporta strings y objetos con hash)
    let ui_url = cfg.ui_manifest_url.trim();
    if !ui_url.is_empty() {
        match fetch_fresh(&agent, ui_url)
            .map_err(|e| format!("Interfaz: {}", net_error(e)))
            .and_then(|r| r.into_string().map_err(|_| "Interfaz: la descarga se cortó a mitad".to_string()))
            .and_then(|raw| {
                serde_json::from_str::<UiManifest>(&raw)
                    .map(|m| (raw, m))
                    .map_err(|_| "Interfaz: el servidor envió una lista de archivos inválida".to_string())
            }) {
            Err(e) => errors.push(e),
            Ok((raw, manifest)) => {
                let _ = std::fs::write(ui_manifest_cache_path(), raw.as_bytes());
                let dst_root = ui_cache_dir();
                let ver_file = dst_root.join(".ui_version");
                let local_ver: u32 = std::fs::read_to_string(&ver_file)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0);
                let version_bumped = manifest.version > 0 && manifest.version != local_ver;

                let base = if !manifest.base_url.is_empty() {
                    manifest.base_url.trim_end_matches('/').to_string()
                } else {
                    ui_url.rsplit_once('/').map(|(a, _)| a.to_string()).unwrap_or_default()
                };
                let total = manifest.files.len().max(1);
                let mut all_ok = true;

                for (idx, entry) in manifest.files.iter().enumerate() {
                    let (raw_path, sha, custom_url) = match entry {
                        UiFileEntry::Name(s) => (s.as_str(), "", ""),
                        UiFileEntry::Obj(f) => (f.path.as_str(), f.sha256.as_str(), f.url.as_str()),
                    };
                    let Some(rel) = sanitize_rel_path(raw_path) else {
                        continue;
                    };
                    // launcher.html es opcional: si falla, el .exe usa el que lleva adentro
                    let optional = rel == "launcher.html";
                    let sha = if optional && sha.is_empty() {
                        manifest.launcher_sha256.as_str()
                    } else {
                        sha
                    };
                    let dest = dst_root.join(&rel);
                    let need_fetch = verify_all || !dest.exists() || !sha.is_empty() || version_bumped;
                    if !need_fetch {
                        continue;
                    }
                    let url = if !custom_url.is_empty() {
                        custom_url.to_string()
                    } else {
                        format!("{}/{}", base, rel)
                    };
                    let pct = 10 + ((idx * 45) / total) as u8;
                    on_progress(SyncProgress::step(
                        "ui",
                        pct,
                        format!("UI v{}: {}", manifest.version, rel),
                    ));
                    match download_if_needed(&agent, &url, &dest, sha, (verify_all || version_bumped) && sha.is_empty()) {
                        Ok(true) => {
                            updated_count += 1;
                            ui_updated = true;
                        }
                        Ok(false) => {}
                        Err(_) if optional => {}
                        Err(e) => {
                            all_ok = false;
                            errors.push(e);
                        }
                    }
                }
                if all_ok && manifest.version > 0 {
                    let _ = std::fs::write(&ver_file, manifest.version.to_string());
                }
            }
        }
    }

    // 3. Sincronizar manifiesto PC oficial (arp_client.dll, arp_bootstrap.exe, mods-pack oficial)
    let pc_url = cfg.manifest_url.trim();
    if !pc_url.is_empty() {
        on_progress(SyncProgress::step(
            "pc",
            60,
            "Buscando actualizaciones del cliente...".into(),
        ));
        let fetched = fetch_fresh(&agent, pc_url)
            .map_err(|e| format!("Cliente PC: {}", net_error(e)))
            .and_then(|r| r.into_string().map_err(|_| "Cliente PC: la descarga se cortó a mitad".to_string()));
        match fetched.and_then(|raw| {
            serde_json::from_str::<PcManifest>(&raw)
                .map(|m| (raw, m))
                .map_err(|_| "Cliente PC: el servidor envió una lista de archivos inválida".to_string())
        }) {
            Err(e) => errors.push(e),
            Ok((raw, manifest)) => {
                let outdated = version_parts(&manifest.launcher_version) > version_parts(env!("CARGO_PKG_VERSION"));
                LAUNCHER_OUTDATED.store(outdated, Ordering::SeqCst);
                let upd_url = if !manifest.launcher_url.trim().is_empty() {
                    manifest.launcher_url.trim().to_string()
                } else {
                    format!(
                        "{}/download/ArgentinaRP-Launcher.zip",
                        if !manifest.base_url.is_empty() {
                            manifest.base_url.trim_end_matches('/')
                        } else {
                            "https://vps3.freepersonalbyscribax.com/rp/launcher/pc"
                        }
                    )
                };
                if let Ok(mut g) = LAUNCHER_UPDATE_INFO.lock() {
                    *g = Some(LauncherUpdateInfo {
                        current_version: env!("CARGO_PKG_VERSION").to_string(),
                        latest_version: manifest.launcher_version.trim().to_string(),
                        url: upd_url,
                        sha256: manifest.launcher_sha256.trim().to_string(),
                        available: outdated,
                    });
                }
                let base = if !manifest.base_url.is_empty() {
                    manifest.base_url.trim_end_matches('/').to_string()
                } else {
                    pc_url.rsplit_once('/').map(|(a, _)| a.to_string()).unwrap_or_default()
                };
                let total = manifest.files.len().max(1);
                let bin_dir = app_data_dir().join("bin");
                // Mods fuera de la carpeta del GTA (anticheat de carpeta limpia + regla legal)
                let mods_root = mods_dir();
                let mut mods_listed: HashSet<String> = HashSet::new();
                let mut bin_all_ok = true;

                for (idx, f) in manifest.files.iter().enumerate() {
                    let Some(rel) = sanitize_rel_path(&f.path) else {
                        continue;
                    };
                    let url = if !f.url.is_empty() {
                        f.url.clone()
                    } else {
                        format!("{}/{}", base, rel)
                    };
                    let is_exec_target = f.target == "bin" || f.target == "mods";
                    if is_exec_target {
                        // Binarios y mods se cargan dentro de gta_sa.exe: exigir hash y HTTPS
                        if f.sha256.trim().is_empty() || !url.to_ascii_lowercase().starts_with("https://") {
                            errors.push(format!("{}: falta sha256 o no es https (ignorado)", rel));
                            if f.target == "bin" {
                                bin_all_ok = false;
                            }
                            continue;
                        }
                    }
                    let dest = match f.target.as_str() {
                        "bin" => {
                            if GAME_RUNNING.load(Ordering::SeqCst) {
                                // No tocar arp_client.dll / arp_bootstrap.exe con el juego abierto
                                pending_bin += 1;
                                bin_all_ok = false;
                                continue;
                            }
                            bin_dir.join(&rel)
                        }
                        "mods" => {
                            mods_listed.insert(rel.to_ascii_lowercase());
                            if GAME_RUNNING.load(Ordering::SeqCst) {
                                // arp_client.dll verifica los mods contra .manifest-pc.json: archivos
                                // y manifest se actualizan juntos, con el juego cerrado
                                pending_bin += 1;
                                bin_all_ok = false;
                                continue;
                            }
                            mods_root.join(&rel)
                        }
                        _ => ui_cache_dir().join(&rel),
                    };
                    let pct = 62 + ((idx * 35) / total) as u8;
                    on_progress(SyncProgress::step(
                        "pc",
                        pct,
                        format!("PC {}: {}", manifest.version, rel),
                    ));
                    match download_if_needed(&agent, &url, &dest, &f.sha256, false) {
                        Ok(true) => {
                            updated_count += 1;
                            if f.target != "bin" && f.target != "mods" {
                                ui_updated = true;
                            }
                        }
                        Ok(false) => {}
                        Err(e) => {
                            if f.target == "bin" {
                                bin_all_ok = false;
                            }
                            errors.push(e);
                        }
                    }
                }
                // Mods que ya no estan publicados: borrarlos (si no, quedarian en disco para siempre)
                if !GAME_RUNNING.load(Ordering::SeqCst) {
                    prune_unlisted(&mods_root, &mods_root, &mods_listed, 0);
                }
                // Guardar el manifest solo si bin\ quedo igual a lo publicado: find_companion_file
                // lo usa para elegir la DLL correcta (si quedo a medias, sigue valiendo el anterior).
                if bin_all_ok {
                    set_pc_manifest(&raw);
                    let mpath = pc_manifest_cache_path();
                    let _ = std::fs::create_dir_all(&bin_dir);
                    let tmp = unique_tmp(&mpath);
                    if std::fs::write(&tmp, raw.as_bytes()).is_ok() && std::fs::rename(&tmp, &mpath).is_err() {
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
            }
        }
    }

    let ok = errors.is_empty();
    let mut detail = if !ok {
        let more = match errors.len() - 1 {
            0 => String::new(),
            n => format!(" (y {} error(es) más)", n),
        };
        format!("No se pudo actualizar. {}{}", errors[0], more)
    } else if updated_count > 0 {
        format!("Sincronización lista ({} archivo(s) actualizados).", updated_count)
    } else {
        "Todos los archivos oficiales están actualizados.".into()
    };
    if pending_bin > 0 {
        detail.push_str(" Cliente PC pendiente: se actualiza al cerrar el juego.");
    }
    on_progress(SyncProgress {
        stage: "done".into(),
        percent: 100,
        detail,
        done: true,
        ok,
        ui_updated,
    });
}
