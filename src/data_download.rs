use crate::anticheat::{is_folder_clean_fast, remove_blocked_entries_in_dir};
use crate::config::{app_data_dir, is_allowed_data_url, LauncherConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

const TMP_DIR_NAME: &str = ".argrp_tmp";
const SAFETY_MARGIN_BYTES: u64 = 150 * 1024 * 1024; // 150 MB extra libres
const IO_BUF_SIZE: usize = 64 * 1024;
const PROGRESS_INTERVAL_MS: u128 = 150;

static DOWNLOAD_RUNNING: AtomicBool = AtomicBool::new(false);
static PAUSE_REQUESTED: AtomicBool = AtomicBool::new(false);
static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn is_downloading() -> bool {
    DOWNLOAD_RUNNING.load(Ordering::SeqCst)
}

pub fn request_pause() {
    PAUSE_REQUESTED.store(true, Ordering::SeqCst);
}

pub fn request_cancel() {
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
}

struct DownloadGuard;
impl Drop for DownloadGuard {
    fn drop(&mut self) {
        DOWNLOAD_RUNNING.store(false, Ordering::SeqCst);
        PAUSE_REQUESTED.store(false, Ordering::SeqCst);
        CANCEL_REQUESTED.store(false, Ordering::SeqCst);
    }
}

/// Manifiesto de paquetes .zip opcionales para PC (/rp/launcher/pc/files/manifest.json).
/// Mismo esquema que el bloque `data` de Android (acepta camelCase y snake_case).
#[derive(Debug, Clone, Deserialize)]
pub struct DataManifest {
    #[serde(default)]
    pub schema: u32,
    #[serde(default, alias = "baseUrl")]
    pub base_url: String,
    #[serde(default, alias = "extractedSize")]
    pub extracted_size: u64,
    #[serde(default)]
    pub files: Vec<DataFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DataFile {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub url: String,
    /// Igual que Android ModSync: si trae "path" es un mod suelto, no un paquete .zip.
    #[serde(default)]
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DataPackInfo {
    pub reachable: bool,
    pub available: bool,
    pub clean_copy_ready: bool,
    pub using_managed_dir: bool,
    pub file_count: usize,
    pub total_bytes: u64,
    pub extracted_bytes: u64,
    pub has_partial: bool,
    pub target_dir: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DataDownloadProgress {
    pub stage: String,
    pub percent: u8,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub speed_bps: u64,
    pub eta_secs: u64,
    pub detail: String,
    pub active: bool,
    pub paused: bool,
    pub done: bool,
    pub ok: bool,
    pub installed_dir: String,
}

impl DataDownloadProgress {
    fn active_step(
        stage: &str,
        percent: u8,
        bytes_done: u64,
        bytes_total: u64,
        speed_bps: u64,
        eta_secs: u64,
        detail: String,
    ) -> Self {
        Self {
            stage: stage.into(),
            percent,
            bytes_done,
            bytes_total,
            speed_bps,
            eta_secs,
            detail,
            active: true,
            paused: false,
            done: false,
            ok: true,
            installed_dir: String::new(),
        }
    }

    fn terminal(stage: &str, percent: u8, detail: String, ok: bool, paused: bool, installed_dir: String) -> Self {
        Self {
            stage: stage.into(),
            percent,
            bytes_done: 0,
            bytes_total: 0,
            speed_bps: 0,
            eta_secs: 0,
            detail,
            active: false,
            paused,
            done: !paused,
            ok,
            installed_dir,
        }
    }
}

pub fn default_install_dir() -> PathBuf {
    app_data_dir().join("game")
}

fn normalize_path_key(p: &Path) -> String {
    let resolved = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = resolved.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
    trimmed.trim_end_matches('\\').to_string()
}

pub fn paths_equal(a: &Path, b: &Path) -> bool {
    let ka = normalize_path_key(a);
    let kb = normalize_path_key(b);
    !ka.is_empty() && ka == kb
}

/// Siempre devuelve la copia aislada administrada por el launcher (`%LOCALAPPDATA%\ArgentinaRP\game`),
/// así nunca se pisa ni modifica el GTA personal que el jugador usa para otros servidores.
pub fn resolve_target_dir(_cfg: &LauncherConfig) -> PathBuf {
    default_install_dir()
}

/// Mod de la copia limpia que fuerza la ventana sin mirar la opcion del launcher
const WINDOWED_ASI: &str = "III.VC.SA.WindowedMode.asi";
/// Sin extension .asi el cargador del juego lo ignora
const WINDOWED_ASI_OFF: &str = "III.VC.SA.WindowedMode.asi.apagado";

/// Prende o apaga el mod de ventana segun "Ventana sin bordes". Solo en la copia limpia que administra
/// el launcher: el GTA propio del jugador no se toca. Llamar con el juego cerrado.
/// Some(true/false) = quedo prendido/apagado recien; None = no hubo que cambiar nada.
pub fn apply_screen_mode(cfg: &LauncherConfig) -> std::io::Result<Option<bool>> {
    let dir = default_install_dir();
    if cfg.gta_dir.trim().is_empty() || !paths_equal(Path::new(cfg.gta_dir.trim()), &dir) {
        return Ok(None);
    }
    set_windowed_asi(&dir, cfg.borderless)
}

fn set_windowed_asi(game_dir: &Path, on: bool) -> std::io::Result<Option<bool>> {
    let active = game_dir.join("scripts").join(WINDOWED_ASI);
    let off = game_dir.join("scripts").join(WINDOWED_ASI_OFF);
    let (from, to) = if on { (&off, &active) } else { (&active, &off) };
    // Prendido con los dos presentes (copia reinstalada): vale el .asi recien instalado
    if !from.is_file() || (on && to.is_file()) {
        return Ok(None);
    }
    std::fs::rename(from, to)?; // reemplaza un .apagado viejo
    Ok(Some(on))
}

pub fn format_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let bf = b as f64;
    if bf >= GB {
        format!("{:.2} GB", bf / GB)
    } else if bf >= MB {
        format!("{:.1} MB", bf / MB)
    } else if bf >= KB {
        format!("{:.0} KB", bf / KB)
    } else {
        format!("{} B", b)
    }
}

fn format_eta(secs: u64) -> String {
    if secs == 0 {
        return String::new();
    }
    if secs >= 3600 {
        format!("~{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("~{}m {}s", secs / 60, secs % 60)
    } else {
        format!("~{}s", secs)
    }
}

fn is_safe_filename(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && !n.contains('/')
        && !n.contains('\\')
        && !n.contains("..")
        && !n.contains(':')
        && !n.chars().any(|c| c.is_control())
}

fn filter_zip_entries(manifest: &DataManifest) -> Vec<DataFile> {
    manifest
        .files
        .iter()
        .filter(|df| df.path.trim().is_empty() && is_safe_filename(&df.name))
        .cloned()
        .collect()
}

fn data_http_agent() -> ureq::Agent {
    // Sin timeout global de solicitud: los paquetes grandes pueden tardar varios minutos.
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .build()
}

fn net_error(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(404, _) => "el servidor no tiene ese archivo publicado (404)".into(),
        ureq::Error::Status(code, _) => format!("el servidor de descargas respondió con error {}", code),
        ureq::Error::Transport(t) => match t.kind() {
            ureq::ErrorKind::Dns => "sin conexión a internet (no se encuentra el servidor)".into(),
            ureq::ErrorKind::ConnectionFailed => {
                "no se pudo conectar al servidor de descargas (caído o bloqueado por firewall/antivirus)".into()
            }
            ureq::ErrorKind::Io => "la conexión se cortó o tardó demasiado".into(),
            _ => format!("error de red ({})", t.kind()),
        },
    }
}

pub fn has_partial_download(dir: &Path) -> bool {
    let tmp = dir.join(TMP_DIR_NAME);
    let Ok(entries) = fs::read_dir(&tmp) else {
        return false;
    };
    entries.flatten().any(|e| {
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        (name.ends_with(".part") || name.ends_with(".zip")) && e.metadata().map(|m| m.len() > 0).unwrap_or(false)
    })
}

pub fn fetch_data_manifest(manifest_url: &str) -> Result<DataManifest, String> {
    let clean = manifest_url.trim();
    if clean.is_empty() {
        return Err("No hay URL de manifiesto de archivos configurada.".into());
    }
    if !is_allowed_data_url(clean) {
        return Err("La URL de archivos no pertenece al servidor oficial (HTTPS requerido).".into());
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let sep = if clean.contains('?') { '&' } else { '?' };
    let url = format!("{}{}t={}", clean, sep, ts);

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout_read(Duration::from_secs(12))
        .build();

    let resp = agent
        .get(&url)
        .set("Accept", "application/json")
        .set("Cache-Control", "no-cache, no-store, must-revalidate")
        .set("Pragma", "no-cache")
        .call()
        .map_err(net_error)?;

    let raw = resp
        .into_string()
        .map_err(|_| "La descarga del manifiesto de archivos se cortó a mitad.".to_string())?;

    let manifest: DataManifest = serde_json::from_str(&raw)
        .map_err(|_| "El servidor devolvió un manifest de archivos inválido.".to_string())?;
    if manifest.schema > 10 {
        return Err(format!(
            "Versión de manifest de archivos no soportada (schema {}). Actualizá el launcher.",
            manifest.schema
        ));
    }
    Ok(manifest)
}

/// Consulta el servidor para informar a la interfaz si hay paquetes disponibles en pc/files/.
pub fn check_data_pack(cfg: &LauncherConfig) -> DataPackInfo {
    let target = resolve_target_dir(cfg);
    let using_managed_dir = !cfg.gta_dir.trim().is_empty() && paths_equal(Path::new(cfg.gta_dir.trim()), &target);
    let has_partial = has_partial_download(&target);
    let clean_copy_ready = !using_managed_dir && !has_partial && is_folder_clean_fast(&target);
    let target_str = target.to_string_lossy().to_string();

    match fetch_data_manifest(&cfg.data_manifest_url) {
        Ok(m) => {
            let zips = filter_zip_entries(&m);
            let total_bytes: u64 = zips.iter().map(|f| f.size).sum();
            let available = !zips.is_empty();
            let summary = if clean_copy_ready {
                "Ya tenés una copia limpia instalada aparte para Argentina RP.".into()
            } else if available {
                let sz = if total_bytes > 0 {
                    format!(" ({})", format_bytes(total_bytes))
                } else {
                    String::new()
                };
                format!(
                    "Copia limpia oficial lista para descargar{} (se instala aparte sin tocar tu GTA).",
                    sz
                )
            } else {
                "Todo al día. Sin descargas adicionales pendientes.".into()
            };
            DataPackInfo {
                reachable: true,
                available,
                clean_copy_ready,
                using_managed_dir,
                file_count: zips.len(),
                total_bytes,
                extracted_bytes: m.extracted_size,
                has_partial,
                target_dir: target_str,
                summary,
            }
        }
        Err(e) => DataPackInfo {
            reachable: false,
            available: false,
            clean_copy_ready,
            using_managed_dir,
            file_count: 0,
            total_bytes: 0,
            extracted_bytes: 0,
            has_partial,
            target_dir: target_str,
            summary: if clean_copy_ready {
                "Ya tenés una copia limpia instalada aparte para Argentina RP.".into()
            } else {
                format!("No se pudo consultar el servidor de actualizaciones: {}", e)
            },
        },
    }
}

fn free_disk_bytes(path: &Path) -> Option<u64> {
    let wide: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_avail,
            &mut total,
            &mut total_free,
        )
    };
    if ok != 0 {
        Some(free_avail)
    } else {
        None
    }
}

fn query_content_length(agent: &ureq::Agent, url: &str) -> u64 {
    if let Ok(resp) = agent.head(url).call() {
        if let Some(cl) = resp.header("Content-Length") {
            if let Ok(n) = cl.trim().parse::<u64>() {
                return n;
            }
        }
    }
    0
}

fn resolve_file_url(df: &DataFile, manifest: &DataManifest, manifest_url: &str) -> Result<String, String> {
    let url = if !df.url.trim().is_empty() {
        df.url.trim().to_string()
    } else {
        let base = if !manifest.base_url.trim().is_empty() {
            manifest.base_url.trim().trim_end_matches('/').to_string()
        } else {
            manifest_url
                .trim()
                .rsplit_once('/')
                .map(|(a, _)| a.to_string())
                .unwrap_or_default()
        };
        format!("{}/{}", base, df.name.trim())
    };
    if !is_allowed_data_url(&url) {
        return Err(format!(
            "{}: la URL de descarga no es HTTPS oficial (rechazada por seguridad).",
            df.name
        ));
    }
    Ok(url)
}

fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    if dst.exists() {
        if let Ok(meta) = fs::metadata(dst) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = fs::set_permissions(dst, perms);
            }
        }
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) => {
            // Fallback por si dst bloqueaba el rename directo
            let _ = fs::remove_file(dst);
            fs::rename(src, dst).or(Err(e))
        }
    }
}

fn check_dir_writable(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| {
        format!(
            "No se pudo crear la carpeta destino ({}). Elegí otra carpeta con permisos de escritura (ej: C:\\Juegos\\ArgentinaRP).",
            e
        )
    })?;
    let probe = dir.join(format!(".arp_write_test_{}", std::process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => Err(format!(
            "No hay permiso de escritura en {}. Elegí otra carpeta (ej: C:\\Juegos\\ArgentinaRP) o dejá la carpeta predeterminada. ({})",
            dir.display(),
            e
        )),
    }
}

enum HashOutcome {
    Done(String),
    Paused,
    Cancelled,
}

fn sha256_file_with_progress<F: Fn(u64, u64)>(path: &Path, on_progress: F) -> Result<HashOutcome, String> {
    let total = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; IO_BUF_SIZE];
    let mut done: u64 = 0;
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    loop {
        if CANCEL_REQUESTED.load(Ordering::SeqCst) {
            return Ok(HashOutcome::Cancelled);
        }
        if PAUSE_REQUESTED.load(Ordering::SeqCst) {
            return Ok(HashOutcome::Paused);
        }
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        done = done.saturating_add(n as u64);
        if last_emit.elapsed().as_millis() >= PROGRESS_INTERVAL_MS {
            on_progress(done, total);
            last_emit = Instant::now();
        }
    }
    on_progress(total, total);
    Ok(HashOutcome::Done(hex::encode(hasher.finalize())))
}

fn verified_marker_matches(tmp_dir: &Path, name: &str, expected_sha: &str, actual_len: u64) -> bool {
    let marker = tmp_dir.join(format!("{}.sha256", name));
    let Ok(raw) = fs::read_to_string(&marker) else {
        return false;
    };
    let want = format!("{}:{}", expected_sha.trim().to_ascii_lowercase(), actual_len);
    raw.trim() == want
}

fn write_verified_marker(tmp_dir: &Path, name: &str, expected_sha: &str, actual_len: u64) {
    let marker = tmp_dir.join(format!("{}.sha256", name));
    let content = format!("{}:{}", expected_sha.trim().to_ascii_lowercase(), actual_len);
    let _ = fs::write(&marker, content);
}

/// Descarga, verifica SHA-256 y extrae todos los paquetes .zip declarados en pc/files/manifest.json.
/// Siempre instala en una carpeta limpia aparte (`%LOCALAPPDATA%\ArgentinaRP\game`) salvo `dest_override`.
pub fn run_download_pipeline<F: Fn(DataDownloadProgress)>(
    cfg: &LauncherConfig,
    dest_override: Option<PathBuf>,
    force_reinstall: bool,
    on_progress: F,
) {
    if DOWNLOAD_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    PAUSE_REQUESTED.store(false, Ordering::SeqCst);
    CANCEL_REQUESTED.store(false, Ordering::SeqCst);
    let _guard = DownloadGuard;

    let target_dir = dest_override.unwrap_or_else(|| resolve_target_dir(cfg));
    let is_managed = paths_equal(&target_dir, &default_install_dir());

    // Si ya existe una copia limpia completa en %LOCALAPPDATA%\ArgentinaRP\game, activarla al instante
    if !force_reinstall && is_managed && !has_partial_download(&target_dir) && is_folder_clean_fast(&target_dir) {
        on_progress(DataDownloadProgress::terminal(
            "done",
            100,
            format!("Copia limpia activada ({}).", target_dir.display()),
            true,
            false,
            target_dir.to_string_lossy().to_string(),
        ));
        return;
    }

    on_progress(DataDownloadProgress::active_step(
        "checking",
        0,
        0,
        0,
        0,
        0,
        "Consultando lista de archivos en el servidor...".into(),
    ));

    let manifest = match fetch_data_manifest(&cfg.data_manifest_url) {
        Ok(m) => m,
        Err(e) => {
            on_progress(DataDownloadProgress::terminal("error", 0, e, false, false, String::new()));
            return;
        }
    };

    let mut files = filter_zip_entries(&manifest);
    if files.is_empty() {
        on_progress(DataDownloadProgress::terminal(
            "error",
            0,
            "Todavía no hay paquetes de instalación disponibles en el servidor. Elegí tu carpeta de GTA San Andreas en Ajustes.".into(),
            false,
            false,
            String::new(),
        ));
        return;
    }

    if let Err(e) = check_dir_writable(&target_dir) {
        on_progress(DataDownloadProgress::terminal("error", 0, e, false, false, String::new()));
        return;
    }

    let tmp_dir = target_dir.join(TMP_DIR_NAME);
    if let Err(e) = fs::create_dir_all(&tmp_dir) {
        on_progress(DataDownloadProgress::terminal(
            "error",
            0,
            format!("No se pudo crear la carpeta temporal de descarga ({}).", e),
            false,
            false,
            String::new(),
        ));
        return;
    }

    let agent = data_http_agent();

    // Resolver URLs y tamaños totales
    let mut urls: Vec<String> = Vec::with_capacity(files.len());
    let mut total_zip_bytes: u64 = 0;
    let mut already_on_disk: u64 = 0;

    for df in &mut files {
        // Sin hash no se descarga nada que despues vaya a la carpeta del juego
        if df.sha256.trim().len() != 64 {
            on_progress(DataDownloadProgress::terminal(
                "error",
                0,
                format!("{}: el servidor no publicó su SHA-256 (rechazado por seguridad).", df.name),
                false,
                false,
                String::new(),
            ));
            return;
        }
        let u = match resolve_file_url(df, &manifest, &cfg.data_manifest_url) {
            Ok(u) => u,
            Err(e) => {
                on_progress(DataDownloadProgress::terminal("error", 0, e, false, false, String::new()));
                return;
            }
        };
        if df.size == 0 {
            df.size = query_content_length(&agent, &u);
        }
        total_zip_bytes = total_zip_bytes.saturating_add(df.size);

        let complete_file = tmp_dir.join(&df.name);
        let part_file = tmp_dir.join(format!("{}.part", df.name));
        if complete_file.is_file() {
            let clen = fs::metadata(&complete_file).map(|m| m.len()).unwrap_or(0);
            if (df.size == 0 || clen == df.size) && verified_marker_matches(&tmp_dir, &df.name, &df.sha256, clen) {
                already_on_disk = already_on_disk.saturating_add(clen);
            } else {
                // Version vieja en .argrp_tmp: descartar para bajar el paquete actual
                let _ = fs::remove_file(&complete_file);
                let _ = fs::remove_file(tmp_dir.join(format!("{}.sha256", df.name)));
            }
        } else if part_file.is_file() {
            already_on_disk = already_on_disk.saturating_add(fs::metadata(&part_file).map(|m| m.len()).unwrap_or(0));
        }
        urls.push(u);
    }

    // Verificar espacio libre en disco
    let expected_extracted = if manifest.extracted_size > 0 {
        manifest.extracted_size
    } else {
        total_zip_bytes.saturating_mul(2)
    };
    let remaining_zip = total_zip_bytes.saturating_sub(already_on_disk);
    let needed = remaining_zip
        .saturating_add(expected_extracted)
        .saturating_add(SAFETY_MARGIN_BYTES);

    if total_zip_bytes > 0 {
        if let Some(avail) = free_disk_bytes(&target_dir) {
            if avail < needed {
                on_progress(DataDownloadProgress::terminal(
                    "error",
                    0,
                    format!(
                        "Espacio insuficiente en disco. Se necesitan al menos {} libres y tenés {} disponibles.",
                        format_bytes(needed),
                        format_bytes(avail)
                    ),
                    false,
                    false,
                    String::new(),
                ));
                return;
            }
        }
    }

    // Descarga con HTTP Range resume
    let mut overall_done = already_on_disk;
    let mut speed_window_start = Instant::now();
    let mut speed_window_bytes: u64 = 0;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut smoothed_speed: f64 = 0.0;

    for (idx, df) in files.iter().enumerate() {
        let complete_file = tmp_dir.join(&df.name);
        let part_file = tmp_dir.join(format!("{}.part", df.name));
        let url = &urls[idx];

        let complete_len = fs::metadata(&complete_file).map(|m| m.len()).unwrap_or(0);
        let already_complete = complete_file.is_file()
            && (df.size == 0 || complete_len == df.size)
            && verified_marker_matches(&tmp_dir, &df.name, &df.sha256, complete_len);
        if already_complete {
            continue;
        }

        let mut downloaded_ok = false;
        let mut last_err = String::new();

        for attempt in 0..5 {
            if CANCEL_REQUESTED.load(Ordering::SeqCst) {
                let _ = fs::remove_dir_all(&tmp_dir);
                on_progress(DataDownloadProgress::terminal(
                    "cancelled",
                    0,
                    "Descarga cancelada.".into(),
                    false,
                    false,
                    String::new(),
                ));
                return;
            }
            if PAUSE_REQUESTED.load(Ordering::SeqCst) {
                let pct = calc_percent(overall_done, total_zip_bytes);
                on_progress(DataDownloadProgress::terminal(
                    "paused",
                    pct,
                    format!("Descarga pausada ({}%). Podés continuarla cuando quieras.", pct),
                    true,
                    true,
                    String::new(),
                ));
                return;
            }

            let mut existing = fs::metadata(&part_file).map(|m| m.len()).unwrap_or(0);
            if df.size > 0 && existing > df.size {
                overall_done = overall_done.saturating_sub(existing);
                let _ = fs::remove_file(&part_file);
                existing = 0;
            }

            let mut req = agent.get(url);
            if existing > 0 {
                req = req.set("Range", &format!("bytes={}-", existing));
            }

            match req.call() {
                Ok(resp) => {
                    let status = resp.status();
                    let append = status == 206;
                    if !append && existing > 0 {
                        // El servidor no acepto Range y mando desde 0
                        overall_done = overall_done.saturating_sub(existing);
                        existing = 0;
                    }

                    let mut out = match OpenOptions::new()
                        .create(true)
                        .write(true)
                        .append(append)
                        .truncate(!append)
                        .open(&part_file)
                    {
                        Ok(f) => f,
                        Err(e) => {
                            last_err = format!("{}: no se pudo abrir archivo temporal ({})", df.name, e);
                            break;
                        }
                    };

                    let mut reader = resp.into_reader();
                    let mut buf = vec![0u8; IO_BUF_SIZE];
                    let mut chunk_err = None;

                    loop {
                        if CANCEL_REQUESTED.load(Ordering::SeqCst) {
                            drop(out);
                            let _ = fs::remove_dir_all(&tmp_dir);
                            on_progress(DataDownloadProgress::terminal(
                                "cancelled",
                                0,
                                "Descarga cancelada.".into(),
                                false,
                                false,
                                String::new(),
                            ));
                            return;
                        }
                        if PAUSE_REQUESTED.load(Ordering::SeqCst) {
                            let _ = out.flush();
                            let pct = calc_percent(overall_done, total_zip_bytes);
                            on_progress(DataDownloadProgress::terminal(
                                "paused",
                                pct,
                                format!("Descarga pausada ({}%). Podés continuarla cuando quieras.", pct),
                                true,
                                true,
                                String::new(),
                            ));
                            return;
                        }

                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                if let Err(e) = out.write_all(&buf[..n]) {
                                    chunk_err = Some(format!(
                                        "{}: error escribiendo en disco (¿espacio lleno o antivirus?): {}",
                                        df.name, e
                                    ));
                                    break;
                                }
                                let n64 = n as u64;
                                existing = existing.saturating_add(n64);
                                overall_done = overall_done.saturating_add(n64);
                                speed_window_bytes = speed_window_bytes.saturating_add(n64);

                                if last_emit.elapsed().as_millis() >= PROGRESS_INTERVAL_MS {
                                    let dt = speed_window_start.elapsed().as_secs_f64();
                                    if dt >= 0.4 {
                                        let inst = speed_window_bytes as f64 / dt;
                                        smoothed_speed = if smoothed_speed <= 1.0 {
                                            inst
                                        } else {
                                            smoothed_speed * 0.65 + inst * 0.35
                                        };
                                        speed_window_start = Instant::now();
                                        speed_window_bytes = 0;
                                    }
                                    let speed_bps = smoothed_speed as u64;
                                    let rem = total_zip_bytes.saturating_sub(overall_done);
                                    let eta = if speed_bps > 1024 && total_zip_bytes > 0 {
                                        rem / speed_bps
                                    } else {
                                        0
                                    };
                                    let pct = calc_percent(overall_done, total_zip_bytes);
                                    let mut detail = if total_zip_bytes > 0 {
                                        format!(
                                            "Descargando {} ({} / {})",
                                            df.name,
                                            format_bytes(overall_done),
                                            format_bytes(total_zip_bytes)
                                        )
                                    } else {
                                        format!("Descargando {} ({})", df.name, format_bytes(overall_done))
                                    };
                                    if speed_bps > 0 {
                                        detail.push_str(&format!(" · {}/s", format_bytes(speed_bps)));
                                    }
                                    let eta_txt = format_eta(eta);
                                    if !eta_txt.is_empty() {
                                        detail.push_str(&format!(" · {}", eta_txt));
                                    }
                                    on_progress(DataDownloadProgress::active_step(
                                        "downloading",
                                        pct,
                                        overall_done,
                                        total_zip_bytes,
                                        speed_bps,
                                        eta,
                                        detail,
                                    ));
                                    last_emit = Instant::now();
                                }
                            }
                            Err(e) => {
                                chunk_err = Some(format!("{}: se cortó la descarga ({})", df.name, e));
                                break;
                            }
                        }
                    }

                    let _ = out.flush();
                    if let Some(ce) = chunk_err {
                        last_err = ce;
                        if attempt < 4 {
                            std::thread::sleep(Duration::from_secs(1 + attempt as u64));
                        }
                        continue;
                    }
                    if df.size > 0 && existing != df.size {
                        last_err = format!(
                            "{}: descarga incompleta ({} / {}). Reintentando...",
                            df.name,
                            format_bytes(existing),
                            format_bytes(df.size)
                        );
                        if attempt < 4 {
                            std::thread::sleep(Duration::from_secs(1 + attempt as u64));
                        }
                        continue;
                    }
                    downloaded_ok = true;
                    break;
                }
                Err(ureq::Error::Status(416, _)) => {
                    // Range invalido: reiniciar .part desde cero
                    overall_done = overall_done.saturating_sub(existing);
                    let _ = fs::remove_file(&part_file);
                    last_err = format!("{}: reiniciando descarga parcial...", df.name);
                }
                Err(e) => {
                    last_err = format!("{}: {}", df.name, net_error(e));
                    if attempt < 4 {
                        std::thread::sleep(Duration::from_secs(1 + attempt as u64));
                    }
                }
            }
        }

        if !downloaded_ok {
            on_progress(DataDownloadProgress::terminal(
                "error",
                calc_percent(overall_done, total_zip_bytes),
                last_err,
                false,
                false,
                String::new(),
            ));
            return;
        }

        // Verificacion SHA-256 (obligatoria, con progreso para archivos grandes)
        {
            let fname = df.name.clone();
            on_progress(DataDownloadProgress::active_step(
                "verifying",
                0,
                0,
                df.size,
                0,
                0,
                format!("Verificando integridad de {}...", fname),
            ));
            match sha256_file_with_progress(&part_file, |done, total| {
                let pct = calc_percent(done, total);
                on_progress(DataDownloadProgress::active_step(
                    "verifying",
                    pct,
                    done,
                    total,
                    0,
                    0,
                    format!("Verificando integridad de {} ({}%)...", fname, pct),
                ));
            }) {
                Ok(HashOutcome::Done(got)) if got.eq_ignore_ascii_case(df.sha256.trim()) => {}
                Ok(HashOutcome::Done(_)) => {
                    let _ = fs::remove_file(&part_file);
                    on_progress(DataDownloadProgress::terminal(
                        "error",
                        0,
                        format!(
                            "{}: el archivo llegó dañado (no coincide el SHA-256). Tocá Reintentar para descargarlo de nuevo.",
                            df.name
                        ),
                        false,
                        false,
                        String::new(),
                    ));
                    return;
                }
                Ok(HashOutcome::Paused) => {
                    on_progress(DataDownloadProgress::terminal(
                        "paused",
                        100,
                        "Verificación pausada. Tocá Continuar para terminar de instalar.".into(),
                        true,
                        true,
                        String::new(),
                    ));
                    return;
                }
                Ok(HashOutcome::Cancelled) => {
                    let _ = fs::remove_dir_all(&tmp_dir);
                    on_progress(DataDownloadProgress::terminal(
                        "cancelled",
                        0,
                        "Descarga cancelada.".into(),
                        false,
                        false,
                        String::new(),
                    ));
                    return;
                }
                Err(e) => {
                    on_progress(DataDownloadProgress::terminal(
                        "error",
                        0,
                        format!("No se pudo verificar {}: {}", df.name, e),
                        false,
                        false,
                        String::new(),
                    ));
                    return;
                }
            }
        }

        let final_len = fs::metadata(&part_file).map(|m| m.len()).unwrap_or(df.size);
        if let Err(e) = replace_file(&part_file, &complete_file) {
            on_progress(DataDownloadProgress::terminal(
                "error",
                0,
                format!("No se pudo finalizar {}: {}", df.name, e),
                false,
                false,
                String::new(),
            ));
            return;
        }
        write_verified_marker(&tmp_dir, &df.name, &df.sha256, final_len);
    }

    // Limpiar restos prohibidos previos solo dentro de la copia administrada (%LOCALAPPDATA%\ArgentinaRP\game)
    if is_managed {
        let _ = remove_blocked_entries_in_dir(&target_dir);
    }

    // Extraccion segura de cada .zip
    for df in &files {
        let zip_path = tmp_dir.join(&df.name);
        match extract_zip_safe(&zip_path, &target_dir, manifest.extracted_size, |done, total, cur_name| {
            let pct = calc_percent(done, total);
            on_progress(DataDownloadProgress::active_step(
                "extracting",
                pct,
                done,
                total,
                0,
                0,
                format!("Extrayendo: {}", cur_name),
            ));
        }) {
            Ok(ExtractOutcome::Completed) => {}
            Ok(ExtractOutcome::Paused) => {
                on_progress(DataDownloadProgress::terminal(
                    "paused",
                    0,
                    "Extracción pausada. Tocá Continuar para terminar de instalar.".into(),
                    true,
                    true,
                    String::new(),
                ));
                return;
            }
            Ok(ExtractOutcome::Cancelled) => {
                let _ = fs::remove_dir_all(&tmp_dir);
                on_progress(DataDownloadProgress::terminal(
                    "cancelled",
                    0,
                    "Instalación cancelada.".into(),
                    false,
                    false,
                    String::new(),
                ));
                return;
            }
            Err(e) => {
                on_progress(DataDownloadProgress::terminal(
                    "error",
                    0,
                    format!("Error extrayendo {}: {}", df.name, e),
                    false,
                    false,
                    String::new(),
                ));
                return;
            }
        }
    }

    // Limpiar temporales solo cuando TODOS los .zip terminaron bien
    let _ = fs::remove_dir_all(&tmp_dir);

    on_progress(DataDownloadProgress::terminal(
        "done",
        100,
        format!("Archivos instalados en {}.", target_dir.display()),
        true,
        false,
        target_dir.to_string_lossy().to_string(),
    ));
}

fn calc_percent(done: u64, total: u64) -> u8 {
    if total == 0 {
        return 0;
    }
    ((done.saturating_mul(100)) / total).min(100) as u8
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExtractOutcome {
    Completed,
    Paused,
    Cancelled,
}

/// Extrae un .zip protegiendo contra zip-slip y quitando carpeta envolvente unica si corresponde.
pub fn extract_zip_safe<F: Fn(u64, u64, &str)>(
    zip_path: &Path,
    target_dir: &Path,
    fallback_total: u64,
    on_progress: F,
) -> Result<ExtractOutcome, String> {
    let file = File::open(zip_path).map_err(|e| format!("no se pudo abrir el .zip ({})", e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("archivo .zip corrupto o inválido ({})", e))?;

    let mut top_levels: HashSet<String> = HashSet::new();
    let mut total_uncompressed: u64 = 0;

    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| format!("entrada .zip inválida ({})", e))?;
        if !entry.is_dir() {
            total_uncompressed = total_uncompressed.saturating_add(entry.size());
        }
        let norm = entry.name().replace('\\', "/");
        let trimmed = norm.trim_start_matches('/');
        if trimmed.contains(':')
            || trimmed.chars().any(|c| c.is_control())
            || trimmed.split('/').any(|seg| seg == "..")
        {
            return Err(format!("ruta insegura dentro del .zip: {}", entry.name()));
        }
        if !trimmed.is_empty() {
            let top = trimmed.split('/').next().unwrap_or("");
            if !top.is_empty() && top != "." {
                top_levels.insert(top.to_string());
            }
        }
    }

    // Regla de carpeta envolvente (misma logica que Android DataDownloadService):
    // si TODO vive dentro de 1 sola carpeta raiz que no es una carpeta estandar del juego, se quita.
    let standard_roots: HashSet<&str> = [
        "anim",
        "audio",
        "data",
        "models",
        "movies",
        "text",
        "samp",
        "cleo",
        "scripts",
        "gta_sa.exe",
        "samp.dll",
        "stream.ini",
        "cinfo.bin",
    ]
    .into_iter()
    .collect();

    let wrapper_prefix = if top_levels.len() == 1 {
        let sole = top_levels.iter().next().unwrap();
        let sole_lower = sole.to_ascii_lowercase();
        if !standard_roots.contains(sole_lower.as_str()) {
            format!("{}/", sole)
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    fs::create_dir_all(target_dir).map_err(|e| format!("no se pudo crear carpeta destino ({})", e))?;
    let target_canon = fs::canonicalize(target_dir)
        .map_err(|e| format!("no se pudo resolver ruta destino ({})", e))?;

    let total_target = if total_uncompressed > 0 {
        total_uncompressed
    } else {
        fallback_total
    };
    let mut extracted_bytes: u64 = 0;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut buf = vec![0u8; IO_BUF_SIZE];

    for i in 0..archive.len() {
        if CANCEL_REQUESTED.load(Ordering::SeqCst) {
            return Ok(ExtractOutcome::Cancelled);
        }
        if PAUSE_REQUESTED.load(Ordering::SeqCst) {
            return Ok(ExtractOutcome::Paused);
        }

        let mut entry = archive.by_index(i).map_err(|e| format!("error leyendo entrada .zip ({})", e))?;
        let norm = entry.name().replace('\\', "/");
        let mut rel = norm.trim_start_matches('/').to_string();

        if !wrapper_prefix.is_empty() {
            let trimmed_wrap = wrapper_prefix.trim_end_matches('/');
            if rel == trimmed_wrap || rel == wrapper_prefix {
                continue;
            }
            if let Some(stripped) = rel.strip_prefix(&wrapper_prefix) {
                rel = stripped.to_string();
            }
        }

        if rel.is_empty() {
            continue;
        }

        // Proteccion Zip-Slip: rechazar rutas relativas peligrosas o absolutas
        if rel.contains(':') || rel.chars().any(|c| c.is_control()) {
            return Err(format!("ruta insegura dentro del .zip: {}", rel));
        }
        let mut dest_path = target_canon.clone();
        for seg in rel.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                return Err(format!("ruta fuera de destino (zip-slip): {}", rel));
            }
            dest_path.push(seg);
        }
        if !dest_path.starts_with(&target_canon) {
            return Err(format!("ruta fuera de destino (zip-slip): {}", rel));
        }

        if entry.is_dir() {
            fs::create_dir_all(&dest_path)
                .map_err(|e| format!("no se pudo crear subcarpeta {} ({})", rel, e))?;
            continue;
        }

        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("no se pudo crear carpeta para {} ({})", rel, e))?;
        }

        let fname = dest_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".into());
        let tmp_new = dest_path.with_file_name(format!(".{}.{}.arp_new", fname, std::process::id()));
        let mut out = File::create(&tmp_new)
            .map_err(|e| format!("no se pudo escribir {} ({})", rel, e))?;

        loop {
            if CANCEL_REQUESTED.load(Ordering::SeqCst) {
                drop(out);
                let _ = fs::remove_file(&tmp_new);
                return Ok(ExtractOutcome::Cancelled);
            }
            if PAUSE_REQUESTED.load(Ordering::SeqCst) {
                drop(out);
                let _ = fs::remove_file(&tmp_new);
                return Ok(ExtractOutcome::Paused);
            }
            let n = entry
                .read(&mut buf)
                .map_err(|e| format!("error descomprimiendo {} ({})", rel, e))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])
                .map_err(|e| format!("error escribiendo {} en disco ({})", rel, e))?;
            extracted_bytes = extracted_bytes.saturating_add(n as u64);

            if last_emit.elapsed().as_millis() >= PROGRESS_INTERVAL_MS {
                on_progress(extracted_bytes, total_target, &rel);
                last_emit = Instant::now();
            }
        }
        out.flush()
            .map_err(|e| format!("error cerrando {} ({})", rel, e))?;
        drop(out);

        replace_file(&tmp_new, &dest_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_new);
            format!("no se pudo instalar {} ({})", rel, e)
        })?;
    }

    on_progress(total_target, total_target, "Listo");
    Ok(ExtractOutcome::Completed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let f = File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn mod_de_ventana_sigue_la_opcion() {
        let dir = std::env::temp_dir().join(format!("arp_ventana_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let scripts = dir.join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        let (asi, off) = (scripts.join(WINDOWED_ASI), scripts.join(WINDOWED_ASI_OFF));

        assert_eq!(set_windowed_asi(&dir, false).unwrap(), None); // sin el mod no pasa nada
        std::fs::write(&asi, b"v1").unwrap();
        assert_eq!(set_windowed_asi(&dir, true).unwrap(), None);
        assert_eq!(set_windowed_asi(&dir, false).unwrap(), Some(false));
        assert!(!asi.exists() && off.exists());
        assert_eq!(set_windowed_asi(&dir, false).unwrap(), None);
        assert_eq!(set_windowed_asi(&dir, true).unwrap(), Some(true));
        assert_eq!(std::fs::read(&asi).unwrap(), b"v1");
        assert!(!off.exists());

        // Copia limpia reinstalada con el mod apagado: aparece de nuevo el .asi
        set_windowed_asi(&dir, false).unwrap();
        std::fs::write(&asi, b"v2").unwrap();
        assert_eq!(set_windowed_asi(&dir, true).unwrap(), None);
        assert_eq!(set_windowed_asi(&dir, false).unwrap(), Some(false));
        assert!(!asi.exists());
        assert_eq!(std::fs::read(&off).unwrap(), b"v2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn el_gta_propio_del_jugador_no_se_toca() {
        let dir = std::env::temp_dir().join(format!("arp_propio_{}", std::process::id()));
        let asi = dir.join("scripts").join(WINDOWED_ASI);
        std::fs::create_dir_all(asi.parent().unwrap()).unwrap();
        std::fs::write(&asi, b"x").unwrap();
        let mut cfg = LauncherConfig::default();
        cfg.gta_dir = dir.to_string_lossy().to_string();
        cfg.borderless = false;
        assert_eq!(apply_screen_mode(&cfg).unwrap(), None);
        assert!(asi.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_android_and_snake_manifest() {
        let raw = r#"{
            "schema": 1,
            "baseUrl": "https://vps3.freepersonalbyscribax.com/rp/launcher/pc/files/",
            "extractedSize": 4096,
            "files": [
                { "name": "pack1.zip", "size": 1024, "sha256": "abc" },
                { "name": "mod.img", "path": "texdb/mod.img", "size": 512, "sha256": "def" },
                { "name": "../bad.zip", "size": 10, "sha256": "" }
            ]
        }"#;
        let m: DataManifest = serde_json::from_str(raw).unwrap();
        assert_eq!(m.extracted_size, 4096);
        let zips = filter_zip_entries(&m);
        assert_eq!(zips.len(), 1);
        assert_eq!(zips[0].name, "pack1.zip");
    }

    #[test]
    fn resolve_target_dir_always_uses_isolated_managed_copy() {
        let mut cfg = LauncherConfig::default();
        cfg.gta_dir = r"C:\Games\MiGTAPersonalConCleo".into();
        let target = resolve_target_dir(&cfg);
        assert_eq!(target, default_install_dir());
        assert!(paths_equal(&target, &default_install_dir()));
        assert!(!paths_equal(Path::new(&cfg.gta_dir), &target));
    }

    #[test]
    fn strips_single_wrapper_folder_but_preserves_standard_folders() {
        let base = std::env::temp_dir().join(format!("arp_dl_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // 1) Wrapper folder -> debe quitarse
        let z1 = base.join("wrapped.zip");
        make_zip(&z1, &[("PaqueteRP/data/handling.cfg", b"ok"), ("PaqueteRP/models/x.img", b"img")]);
        let dst1 = base.join("out1");
        let res1 = extract_zip_safe(&z1, &dst1, 0, |_, _, _| {}).unwrap();
        assert_eq!(res1, ExtractOutcome::Completed);
        assert_eq!(fs::read(dst1.join("data/handling.cfg")).unwrap(), b"ok");
        assert_eq!(fs::read(dst1.join("models/x.img")).unwrap(), b"img");

        // 2) Carpeta estandar unica (audio/) -> NO debe quitarse
        let z2 = base.join("audio_only.zip");
        make_zip(&z2, &[("audio/SFX/test.wav", b"wav")]);
        let dst2 = base.join("out2");
        let res2 = extract_zip_safe(&z2, &dst2, 0, |_, _, _| {}).unwrap();
        assert_eq!(res2, ExtractOutcome::Completed);
        assert_eq!(fs::read(dst2.join("audio/SFX/test.wav")).unwrap(), b"wav");

        // 3) Zip-slip (entrada unica y mixta) -> deben rechazarse antes de escribir nada
        let z3 = base.join("evil.zip");
        make_zip(&z3, &[("../escape.txt", b"nope")]);
        let dst3 = base.join("out3");
        assert!(extract_zip_safe(&z3, &dst3, 0, |_, _, _| {}).is_err());

        let z4 = base.join("evil_mixed.zip");
        make_zip(&z4, &[("data/ok.txt", b"ok"), ("sub/../../escape.txt", b"nope")]);
        let dst4 = base.join("out4");
        assert!(extract_zip_safe(&z4, &dst4, 0, |_, _, _| {}).is_err());
        assert!(!dst4.join("data/ok.txt").exists());

        let _ = fs::remove_dir_all(&base);
    }
}
