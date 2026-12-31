use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
use winreg::RegKey;

pub const SERVER_HOST: &str = "186.64.123.111";
pub const SERVER_PORT: u16 = 7777;
const OFFICIAL_URL_PREFIX: &str = "https://vps3.freepersonalbyscribax.com/rp/launcher/";
const OFFICIAL_LAUNCHER_GITHUB_PREFIX: &str =
    "https://github.com/Scribax/argentinarp-launcher/releases/";
pub const DEFAULT_PC_MANIFEST_URL: &str =
    "https://vps3.freepersonalbyscribax.com/rp/launcher/pc/manifest-pc.json";
pub const DEFAULT_UI_MANIFEST_URL: &str =
    "https://vps3.freepersonalbyscribax.com/rp/launcher/ui/manifest.json";
pub const DEFAULT_DATA_MANIFEST_URL: &str =
    "https://vps3.freepersonalbyscribax.com/rp/launcher/pc/files/manifest.json";

pub const NEWS_URL: &str = "https://vps3.freepersonalbyscribax.com/rp/launcher/news.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LauncherConfig {
    pub nickname: String,
    pub gta_dir: String,
    pub borderless: bool,
    /// Ya se eligio el modo de pantalla segun la RAM (una sola vez; despues manda el jugador)
    pub pantalla_revisada: bool,
    pub manifest_url: String,
    pub ui_manifest_url: String,
    pub data_manifest_url: String,
    pub base_game_url: String,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        let (reg_dir, reg_nick) = read_samp_registry();
        let gta_dir = reg_dir.unwrap_or_else(detect_default_gta_dir);
        let nickname = reg_nick.unwrap_or_else(|| "Jugador_RP".to_string());
        Self {
            nickname,
            gta_dir,
            borderless: true,
            pantalla_revisada: false,
            manifest_url: DEFAULT_PC_MANIFEST_URL.to_string(),
            ui_manifest_url: DEFAULT_UI_MANIFEST_URL.to_string(),
            data_manifest_url: DEFAULT_DATA_MANIFEST_URL.to_string(),
            base_game_url: String::new(),
        }
    }
}

/// PC floja = 4 GB de RAM o menos (Windows informa algo menos de lo instalado)
const LOW_RAM_MB: u64 = 4096;

fn total_ram_mb() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut ms) } != 0).then_some(ms.ullTotalPhys / (1024 * 1024))
}

pub fn app_data_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .or_else(|_| std::env::var("APPDATA"))
        .unwrap_or_else(|_| ".".to_string());
    let dir = PathBuf::from(base).join("ArgentinaRP");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn config_path() -> PathBuf {
    app_data_dir().join("config.json")
}

pub fn ui_cache_dir() -> PathBuf {
    let dir = app_data_dir().join("ui");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Mods oficiales (reemplazos .dff/.txd + mods.json). Vive FUERA de la carpeta del GTA:
/// arp_client.dll arma su propio .img en runtime, el juego del jugador queda intacto.
pub fn mods_dir() -> PathBuf {
    let dir = app_data_dir().join("mods");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn webview_data_dir() -> PathBuf {
    let dir = app_data_dir().join("webview2");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Los manifests definen que binarios y mods se cargan en el juego: solo se aceptan del servidor
/// oficial (editar config.json no alcanza para apuntar a otro). `--features dev` lo permite.
fn official_url(url: &str, default: &str) -> String {
    let u = url.trim();
    if !u.is_empty() && (cfg!(feature = "dev") || u.starts_with(OFFICIAL_URL_PREFIX)) {
        u.to_string()
    } else {
        default.to_string()
    }
}

/// Valida que una URL de descarga de paquetes pertenezca al servidor oficial HTTPS (o HTTPS en --features dev).
pub fn is_allowed_data_url(url: &str) -> bool {
    let u = url.trim();
    if !u.starts_with("https://") {
        return false;
    }
    cfg!(feature = "dev") || u.starts_with(OFFICIAL_URL_PREFIX)
}

/// Valida que una URL de auto-actualización del launcher pertenezca al servidor oficial
/// o a las Releases del repositorio oficial en GitHub (el SHA-256 siempre viene del manifest).
pub fn is_allowed_launcher_update_url(url: &str) -> bool {
    let u = url.trim();
    if !u.starts_with("https://") {
        return false;
    }
    cfg!(feature = "dev")
        || u.starts_with(OFFICIAL_URL_PREFIX)
        || u.starts_with(OFFICIAL_LAUNCHER_GITHUB_PREFIX)
}

impl LauncherConfig {
    pub fn enforce_official_urls(&mut self) {
        self.manifest_url = official_url(&self.manifest_url, DEFAULT_PC_MANIFEST_URL);
        self.ui_manifest_url = official_url(&self.ui_manifest_url, DEFAULT_UI_MANIFEST_URL);
        self.data_manifest_url = official_url(&self.data_manifest_url, DEFAULT_DATA_MANIFEST_URL);
    }

    /// En PCs flojas arranca en pantalla completa: la ventana sin bordes les baja mucho los FPS.
    /// Corre una sola vez por instalacion; si el jugador la vuelve a prender, se respeta.
    /// Devuelve true si hay que guardar.
    fn choose_screen_mode(&mut self, ram_mb: Option<u64>) -> bool {
        if self.pantalla_revisada {
            return false;
        }
        let Some(ram) = ram_mb else { return false };
        self.pantalla_revisada = true;
        if ram <= LOW_RAM_MB {
            self.borderless = false;
        }
        true
    }

    pub fn load() -> Self {
        let path = config_path();
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<LauncherConfig>(&raw) {
                if cfg.gta_dir.trim().is_empty() {
                    let (reg_dir, _) = read_samp_registry();
                    cfg.gta_dir = reg_dir.unwrap_or_else(detect_default_gta_dir);
                }
                cfg.enforce_official_urls();
                if cfg.choose_screen_mode(total_ram_mb()) {
                    let _ = cfg.save();
                }
                return cfg;
            }
        }
        let mut def = Self::default();
        def.choose_screen_mode(total_ram_mb());
        let _ = def.save();
        def
    }

    pub fn save(&self) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        // Escritura atomica: tmp + rename (un corte a mitad no deja config.json vacio/corrupto)
        let path = config_path();
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        write_samp_registry_nick(&self.nickname);
        Ok(())
    }
}

fn read_samp_registry() -> (Option<String>, Option<String>) {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = match hkcu.open_subkey_with_flags("Software\\SAMP", KEY_READ) {
        Ok(k) => k,
        Err(_) => return (None, None),
    };
    let gta_dir = key.get_value::<String, _>("gta_sa_exe").ok().and_then(|exe| {
        Path::new(&exe)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
    });
    let nick = key
        .get_value::<String, _>("PlayerName")
        .ok()
        .filter(|s| !s.trim().is_empty());
    (gta_dir, nick)
}

fn write_samp_registry_nick(nick: &str) {
    let clean = nick.trim();
    if clean.is_empty() {
        return;
    }
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok((key, _)) = hkcu.create_subkey_with_flags("Software\\SAMP", KEY_WRITE) {
        let _ = key.set_value("PlayerName", &clean);
    }
}

fn detect_default_gta_dir() -> String {
    let managed = app_data_dir().join("game");
    if managed.join("gta_sa.exe").exists() {
        return managed.to_string_lossy().to_string();
    }
    let candidates = [
        r"D:\_GAMING\GTA SA",
        r"C:\Program Files (x86)\Rockstar Games\GTA San Andreas",
        r"C:\Program Files\Rockstar Games\GTA San Andreas",
        r"C:\Games\GTA San Andreas",
        r"D:\Games\GTA San Andreas",
    ];
    for c in candidates {
        if Path::new(c).join("gta_sa.exe").exists() {
            return c.to_string();
        }
    }
    String::new()
}

/// Copia local del manifest-pc.json descargado en la ultima sync (lo escribe sync.rs)
pub fn pc_manifest_cache_path() -> PathBuf {
    app_data_dir().join("bin").join(".manifest-pc.json")
}

/// manifest-pc.json tal como lo mando el servidor en esta ejecucion. Se prefiere a la copia en
/// disco, que se puede editar entre la sync y el arranque del juego.
static PC_MANIFEST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn set_pc_manifest(raw: &str) {
    if let Ok(mut g) = PC_MANIFEST.lock() {
        *g = Some(raw.to_string());
    }
}

fn pc_manifest_raw() -> Option<String> {
    let mem = PC_MANIFEST.lock().ok().and_then(|g| g.clone());
    mem.or_else(|| std::fs::read_to_string(pc_manifest_cache_path()).ok())
}

/// sha256 del manifest PC vigente: arp_client.dll lo compara con el de disco antes de cargar mods
pub fn pc_manifest_sha() -> Option<String> {
    pc_manifest_raw().map(|raw| hex::encode(Sha256::digest(raw.as_bytes())))
}

/// sha256 esperado para `filename` (target "bin") segun el ultimo manifest PC descargado
fn expected_bin_sha(filename: &str) -> Option<String> {
    let raw = pc_manifest_raw()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let files = v.get("files")?.as_array()?;
    files.iter().find_map(|f| {
        let path = f.get("path")?.as_str()?.replace('\\', "/");
        let target = f.get("target").and_then(|t| t.as_str()).unwrap_or("");
        let name = path.rsplit('/').next().unwrap_or(&path);
        if target == "bin" && name.eq_ignore_ascii_case(filename) {
            let sha = f.get("sha256")?.as_str()?.trim().to_string();
            if !sha.is_empty() {
                return Some(sha);
            }
        }
        None
    })
}

fn file_matches_sha(path: &Path, sha: &str) -> bool {
    crate::anticheat::sha256_file(path)
        .map(|h| h.eq_ignore_ascii_case(sha))
        .unwrap_or(false)
}

/// Busca un binario companero (cache bin\ o junto al exe) que coincida con el sha256 del
/// manifest-pc.json: todos cargan la version publicada en vps3. Si ninguno coincide devuelve None,
/// nunca un binario sin verificar.
/// `ARP_PREFER_LOCAL_BIN=1` fuerza el binario local; solo existe en `--features dev`.
pub fn find_companion_file(filename: &str) -> Option<PathBuf> {
    let cache = app_data_dir().join("bin").join(filename);
    let mut local_cand: Option<PathBuf> = None;

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p1 = dir.join(filename);
            if p1.exists() {
                local_cand = Some(p1);
            } else {
                for up in ["..\\..\\dist", "..\\..\\..\\dist", "..\\dist"] {
                    let p = dir.join(up).join(filename);
                    if p.exists() {
                        local_cand = Some(p);
                        break;
                    }
                }
            }
        }
    }

    let prefer_local = cfg!(feature = "dev")
        && std::env::var("ARP_PREFER_LOCAL_BIN").map(|v| v == "1").unwrap_or(false);
    if prefer_local && local_cand.is_some() {
        return local_cand;
    }

    let sha = expected_bin_sha(filename)?;
    if cache.is_file() && file_matches_sha(&cache, &sha) {
        return Some(cache);
    }
    local_cand.filter(|local| file_matches_sha(local, &sha))
}

/// La UI compartida en cache alcanza para abrir los overlays
pub fn ui_cache_ready() -> bool {
    let d = ui_cache_dir();
    d.join("index.html").is_file() && d.join("hud_overlay.html").is_file()
}

/// Copia del ui/manifest.json bajado de vps3 en la ultima sync (lo escribe sync.rs).
/// No es el manifest.json de ui\\, que puede venir del seed local.
pub fn ui_manifest_cache_path() -> PathBuf {
    app_data_dir().join(".ui-manifest.json")
}

/// launcher.html de la UI sincronizada: solo si su sha256 coincide con `launcher_sha256`
/// del manifest descargado. Sirve para actualizar la interfaz sin reinstalar el .exe.
pub fn synced_launcher_html() -> Option<String> {
    let raw = std::fs::read_to_string(ui_manifest_cache_path()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let sha = v.get("launcher_sha256")?.as_str()?.trim();
    let bytes = std::fs::read(ui_cache_dir().join("launcher.html")).ok()?;
    if !hex::encode(Sha256::digest(&bytes)).eq_ignore_ascii_case(sha) {
        return None;
    }
    let html = String::from_utf8(bytes).ok()?;
    (html.trim_start_matches('\u{feff}').starts_with("<!DOCTYPE")
        && html.contains("window.ARPLauncher")
        && html.contains("applyDataPack")
        && html.contains("applyLauncherUpdate"))
        .then_some(html)
}

/// Busca la carpeta SERVIDOR/interfaz-compartida local (para desarrollo / seed offline)
pub fn find_local_shared_ui_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for rel in [
                "ui",
                "..\\SERVIDOR\\interfaz-compartida",
                "..\\..\\SERVIDOR\\interfaz-compartida",
                "..\\..\\..\\SERVIDOR\\interfaz-compartida",
                "..\\..\\..\\..\\SERVIDOR\\interfaz-compartida",
            ] {
                let cand = dir.join(rel);
                if cand.join("index.html").exists() && cand.join("hud_overlay.html").exists() {
                    return Some(cand);
                }
            }
        }
    }
    if let Ok(custom) = std::env::var("ARP_LOCAL_UI_DIR") {
        let p = PathBuf::from(custom);
        if p.join("index.html").exists() {
            return Some(p);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_vieja(borderless: bool) -> LauncherConfig {
        // config.json de un launcher anterior: sin pantalla_revisada
        serde_json::from_str(&format!(r#"{{"nickname":"A_B","gta_dir":"C:\\GTA","borderless":{borderless}}}"#)).unwrap()
    }

    #[test]
    fn pc_floja_pasa_a_pantalla_completa_una_sola_vez() {
        let mut c = cfg_vieja(true);
        assert!(c.choose_screen_mode(Some(3748)));
        assert!(!c.borderless);
        c.borderless = true; // el jugador la vuelve a prender
        let mut c: LauncherConfig = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert!(!c.choose_screen_mode(Some(3748)));
        assert!(c.borderless);
    }

    #[test]
    fn pc_con_mas_ram_no_cambia() {
        for elegido in [true, false] {
            let mut c = cfg_vieja(elegido);
            assert!(c.choose_screen_mode(Some(8100)));
            assert_eq!(c.borderless, elegido);
        }
    }

    #[test]
    fn sin_dato_de_ram_no_decide() {
        let mut c = cfg_vieja(true);
        assert!(!c.choose_screen_mode(None));
        assert!(c.borderless && !c.pantalla_revisada);
        assert!(total_ram_mb().unwrap() > 512);
    }

    #[test]
    fn launcher_update_url_acepta_github_y_vps_oficial() {
        assert!(is_allowed_launcher_update_url(
            "https://github.com/Scribax/argentinarp-launcher/releases/download/v1.5.5/ArgentinaRP-Launcher.zip"
        ));
        assert!(is_allowed_launcher_update_url(
            "https://github.com/Scribax/argentinarp-launcher/releases/latest/download/ArgentinaRP-Launcher.zip"
        ));
        assert!(is_allowed_launcher_update_url(
            "https://vps3.freepersonalbyscribax.com/rp/launcher/pc/download/ArgentinaRP-Launcher.zip"
        ));
        assert!(!is_allowed_launcher_update_url(
            "http://github.com/Scribax/argentinarp-launcher/releases/latest/download/ArgentinaRP-Launcher.zip"
        ));
        assert!(!is_allowed_launcher_update_url(
            "https://github.com/OtroUsuario/argentinarp-launcher/releases/latest/download/ArgentinaRP-Launcher.zip"
        ));
    }
}
