use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ};
use winreg::RegKey;

// Sal compartida con SERVIDOR/gamemode-openmp/src/player/webui_bridge.inc (SHA256_PassHash)
pub const ARP_AC_SHARED_SALT: &str = match option_env!("ARP_AC_SHARED_SALT") {
    Some(s) => s,
    None => "ARP_DEV_LOCAL_SALT",
};

// SHA-256 oficial de samp.dll 0.3.7-R5 y gta_sa.exe US 1.0
pub const EXPECTED_SAMP_R5_SHA256: &str =
    "b72b5dbe725f81864ca3f78bc7063bda56cc05fc7188af822fa7a754432553a2";
pub const EXPECTED_GTASA_10_SHA256: &str =
    "f01a00ce950fa40ca1ed59df0e789848c6edcf6405456274965885d0929343ac";

// Extensiones prohibidas (cheats/scripts no autorizados)
const BLOCKED_EXTENSIONS: &[&str] = &["cleo", "cs", "sf", "lua", "luac"];

// Nombres de archivos o carpetas prohibidos en el juego
const BLOCKED_EXACT_FILES: &[&str] = &[
    "d3d9.dll",
    "mod_sa.ini",
    "cleo.asi",
    "cleo_redux.asi",
    "sampfuncs.asi",
    "moonloader.asi",
    "silentaim.asi",
    "sobeit.dll",
];

const BLOCKED_SUBSTRINGS: &[&str] = &[
    "sobeit",
    "aimbot",
    "wallhack",
    "airbreak",
    "godmode",
    "sampfuncs",
    "moonloader",
    "cleo",
    "cheat",
    "ultrawh",
    "rapidfire",
    "nop_",
];

// ASIs tecnicos seguros permitidos (estabilidad/widescreen/ventana/modloader oficial)
const WHITELISTED_ASI: &[&str] = &[
    "silentpatchsa.asi",
    "gtasa.widescreenfix.asi",
    "iii.vc.sa.windowedmode.asi",
    "frameratevigilante.sa.asi",
    "optimiser.asi",
    "modloader.asi",
    "mixsets.asi",
    "crashinfo.sa.asi",
    "fastload.asi",
    "rundll32.asi",
    "sampgraphicrestore.asi",
    "arp_client.asi",
];

// Procesos bloqueados mientras Argentina RP esta corriendo. Se compara el NOMBRE EXACTO del
// ejecutable (en minusculas): con substring "ida64" marcaba aida64.exe, "xenos" cualquier
// programa que lo contuviera, etc.
const BLOCKED_PROCESSES: &[&str] = &[
    "cheatengine.exe",
    "cheat engine.exe",
    "cheatengine-x86_64.exe",
    "cheatengine-x86_64-sse4-avx2.exe",
    "cheatengine-i386.exe",
    "x64dbg.exe",
    "x32dbg.exe",
    "x96dbg.exe",
    "ollydbg.exe",
    "processhacker.exe",
    "systeminformer.exe",
    "extreme injector v3.exe",
    "extremeinjector.exe",
    "xenos.exe",
    "xenos64.exe",
    "gh injector - x86.exe",
    "gh injector - x64.exe",
    "gh_injector.exe",
    "ghinjector.exe",
    "artmoney.exe",
    "wemod.exe",
    "ida.exe",
    "ida64.exe",
    "idaq.exe",
    "idaq64.exe",
];

// Prefijos inequivocos (variantes de version de Cheat Engine, p.ej. "cheatengine-x86_64-7.5.exe").
// Solo prefijo, nunca substring en el medio del nombre.
const BLOCKED_PROCESS_PREFIXES: &[&str] = &["cheatengine-"];

fn is_blocked_process(name_lower: &str) -> bool {
    BLOCKED_PROCESSES.contains(&name_lower)
        || BLOCKED_PROCESS_PREFIXES.iter().any(|p| name_lower.starts_with(p))
}

#[derive(Debug, Clone, Serialize)]
pub struct AnticheatReport {
    pub clean: bool,
    pub gta_found: bool,
    pub samp_found: bool,
    pub samp_r5_verified: bool,
    pub gtasa_v10_verified: bool,
    pub hwid_short: String,
    pub blocked_files: Vec<String>,
    pub blocked_processes: Vec<String>,
    pub warnings: Vec<String>,
    pub summary: String,
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn compute_hwid() -> String {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let guid = hklm
        .open_subkey_with_flags("SOFTWARE\\Microsoft\\Cryptography", KEY_READ)
        .ok()
        .and_then(|k| k.get_value::<String, _>("MachineGuid").ok())
        .unwrap_or_else(|| "NO_GUID".to_string());
    let comp = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".to_string());
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "USR".to_string());

    let mut hasher = Sha256::new();
    hasher.update(format!("ARP-HWID-V1:{}:{}:{}", guid, comp, user).as_bytes());
    hex::encode_upper(hasher.finalize())
}

pub fn hwid_short() -> String {
    compute_hwid().chars().take(16).collect()
}

/// Respuesta criptografica compatible 1:1 con SHA256_PassHash de open.mp:
/// SHA256(format!("{}:{}:{}", nonce, hwid16, flags) + ARP_AC_SHARED_SALT) en HEX MAYUSCULAS
pub fn compute_handshake_token(nonce: &str, hwid16: &str, flags: &str) -> String {
    let mut hasher = Sha256::new();
    let payload = format!("{}:{}:{}", nonce.trim(), hwid16.trim(), flags.trim());
    hasher.update(payload.as_bytes());
    hasher.update(ARP_AC_SHARED_SALT.as_bytes());
    hex::encode_upper(hasher.finalize())
}

pub fn scan_running_processes() -> Vec<String> {
    let mut found = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return found;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let end = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                let name = String::from_utf16_lossy(&pe.szExeFile[..end]).to_lowercase();
                if is_blocked_process(&name) {
                    if !found.contains(&name) {
                        found.push(name);
                    }
                }
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    found
}

/// `pid` existe y es gta_sa.exe (el nombre evita confundirse con un PID reutilizado)
pub fn is_gta_process(pid: u32) -> bool {
    let mut result = false;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut pe) != 0;
        while more {
            if pe.th32ProcessID == pid {
                let end = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                result = String::from_utf16_lossy(&pe.szExeFile[..end]).eq_ignore_ascii_case("gta_sa.exe");
                break;
            }
            more = Process32NextW(snap, &mut pe) != 0;
        }
        CloseHandle(snap);
    }
    result
}

pub fn check_loaded_modules_csv(csv: &str) -> Vec<String> {
    let allowed: HashSet<&str> = WHITELISTED_ASI.iter().copied().collect();
    let mut bad = Vec::new();
    for raw in csv.split(',') {
        let m = raw.trim().to_lowercase();
        if m.is_empty() || m == "samp.dll" || m == "arp_client.dll" || m == "d3d9.dll" {
            continue;
        }
        if allowed.contains(m.as_str()) {
            continue;
        }
        if m.ends_with(".cleo")
            || m.ends_with(".sf")
            || BLOCKED_SUBSTRINGS.iter().any(|s| m.contains(s))
            || m.ends_with(".asi")
        {
            bad.push(m);
        }
    }
    bad
}

fn scan_dir_recursive(
    root: &Path,
    dir: &Path,
    depth: usize,
    whitelist: &HashSet<&str>,
    blocked: &mut Vec<String>,
) {
    if depth > 3 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_lowercase();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();

        if path.is_dir() {
            if matches!(name.as_str(), "cleo" | "moonloader" | "sampfuncs") {
                blocked.push(format!("{}\\ (carpeta prohibida)", rel));
                continue;
            }
            if matches!(name.as_str(), "scripts" | "modloader" | "plugins") {
                scan_dir_recursive(root, &path, depth + 1, whitelist, blocked);
            }
            continue;
        }

        if BLOCKED_EXACT_FILES.contains(&name.as_str()) {
            blocked.push(rel);
            continue;
        }

        if let Some(ext) = path.extension().and_then(|e| e.to_str()).map(|s| s.to_lowercase()) {
            if BLOCKED_EXTENSIONS.contains(&ext.as_str()) {
                blocked.push(rel);
                continue;
            }
            if ext == "asi" {
                if !whitelist.contains(name.as_str()) {
                    blocked.push(format!("{} (ASI no autorizado)", rel));
                }
                continue;
            }
        }

        if BLOCKED_SUBSTRINGS.iter().any(|s| name.contains(s)) {
            blocked.push(rel);
        }
    }
}

fn clean_dir_recursive(dir: &Path, depth: usize, whitelist: &HashSet<&str>, removed: &mut usize) {
    if depth > 3 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_lowercase();

        if path.is_dir() {
            if matches!(name.as_str(), "cleo" | "moonloader" | "sampfuncs") {
                if std::fs::remove_dir_all(&path).is_ok() {
                    *removed += 1;
                }
                continue;
            }
            if matches!(name.as_str(), "scripts" | "modloader" | "plugins") {
                clean_dir_recursive(&path, depth + 1, whitelist, removed);
            }
            continue;
        }

        let is_blocked_file = BLOCKED_EXACT_FILES.contains(&name.as_str())
            || match path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_lowercase())
            {
                Some(ref ext) if BLOCKED_EXTENSIONS.contains(&ext.as_str()) => true,
                Some(ref ext) if ext == "asi" => !whitelist.contains(name.as_str()),
                _ => BLOCKED_SUBSTRINGS.iter().any(|s| name.contains(s)),
            };

        if is_blocked_file {
            if let Ok(meta) = std::fs::metadata(&path) {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    let _ = std::fs::set_permissions(&path, perms);
                }
            }
            if std::fs::remove_file(&path).is_ok() {
                *removed += 1;
            }
        }
    }
}

/// Comprobación rápida de carpeta limpia (sin hashear exe/dll ni listar procesos).
pub fn is_folder_clean_fast(dir: &Path) -> bool {
    if !dir.join("gta_sa.exe").is_file() || !dir.join("samp.dll").is_file() {
        return false;
    }
    let whitelist: HashSet<&str> = WHITELISTED_ASI.iter().copied().collect();
    let mut blocked = Vec::new();
    scan_dir_recursive(dir, dir, 0, &whitelist, &mut blocked);
    blocked.is_empty()
}

/// Borra archivos/carpetas prohibidos dentro de una carpeta administrada por el launcher
/// (el caller garantiza que solo se llama sobre `%LOCALAPPDATA%\ArgentinaRP\game`, nunca sobre el GTA personal).
pub fn remove_blocked_entries_in_dir(root: &Path) -> usize {
    if !root.is_dir() {
        return 0;
    }
    let whitelist: HashSet<&str> = WHITELISTED_ASI.iter().copied().collect();
    let mut removed = 0usize;
    clean_dir_recursive(root, 0, &whitelist, &mut removed);
    removed
}

pub fn scan_gta_directory(gta_dir_str: &str) -> AnticheatReport {
    let hwid = hwid_short();
    let dir = Path::new(gta_dir_str.trim());
    let mut report = AnticheatReport {
        clean: false,
        gta_found: false,
        samp_found: false,
        samp_r5_verified: false,
        gtasa_v10_verified: false,
        hwid_short: hwid,
        blocked_files: Vec::new(),
        blocked_processes: scan_running_processes(),
        warnings: Vec::new(),
        summary: String::new(),
    };

    if gta_dir_str.trim().is_empty() || !dir.exists() {
        report.summary = "Elegí tu carpeta de GTA San Andreas (v1.0 con SA-MP 0.3.7-R5).".into();
        return report;
    }

    let gta_exe = dir.join("gta_sa.exe");
    let samp_dll = dir.join("samp.dll");
    report.gta_found = gta_exe.exists();
    report.samp_found = samp_dll.exists();

    if report.gta_found {
        if let Ok(hash) = sha256_file(&gta_exe) {
            report.gtasa_v10_verified = hash.eq_ignore_ascii_case(EXPECTED_GTASA_10_SHA256);
            if !report.gtasa_v10_verified {
                report
                    .warnings
                    .push("gta_sa.exe difiere del hash US 1.0 estandar (puede funcionar igual).".into());
            }
        }
    }

    if report.samp_found {
        if let Ok(hash) = sha256_file(&samp_dll) {
            report.samp_r5_verified = hash.eq_ignore_ascii_case(EXPECTED_SAMP_R5_SHA256);
            if !report.samp_r5_verified {
                report.warnings.push(
                    "samp.dll no coincide con 0.3.7-R5 oficial; el overlay HTML requiere 0.3.7-R5.".into(),
                );
            }
        }
    }

    let whitelist: HashSet<&str> = WHITELISTED_ASI.iter().copied().collect();
    scan_dir_recursive(dir, dir, 0, &whitelist, &mut report.blocked_files);

    report.clean = report.gta_found
        && report.samp_found
        && report.blocked_files.is_empty()
        && report.blocked_processes.is_empty();

    report.summary = if !report.gta_found {
        "No se encontró gta_sa.exe en la carpeta elegida.".into()
    } else if !report.samp_found {
        "Falta samp.dll: instalá SA-MP 0.3.7-R5 en la carpeta de GTA.".into()
    } else if !report.blocked_files.is_empty() {
        format!(
            "Anticheat: {} archivo(s) prohibido(s). Sacalos de la carpeta para poder entrar.",
            report.blocked_files.len()
        )
    } else if !report.blocked_processes.is_empty() {
        format!(
            "Anticheat: cerrá estos programas antes de jugar ({}).",
            report.blocked_processes.join(", ")
        )
    } else if report.samp_r5_verified {
        "Juego limpio verificado (GTA SA 1.0 + SA-MP 0.3.7-R5 + Anticheat OK).".into()
    } else {
        "Carpeta limpia. Advertencia: se recomienda SA-MP 0.3.7-R5 oficial.".into()
    };

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn fast_clean_check_and_cleanup_work() {
        let base = std::env::temp_dir().join(format!("arp_ac_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("cleo")).unwrap();
        fs::create_dir_all(base.join("scripts")).unwrap();
        fs::write(base.join("gta_sa.exe"), b"exe").unwrap();
        fs::write(base.join("samp.dll"), b"dll").unwrap();
        fs::write(base.join("cleo/mod.cs"), b"cs").unwrap();
        fs::write(base.join("d3d9.dll"), b"hook").unwrap();
        fs::write(base.join("scripts/SAMPGraphicRestore.asi"), b"ok").unwrap();
        fs::write(base.join("scripts/unknown_hack.asi"), b"bad").unwrap();

        assert!(!is_folder_clean_fast(&base));

        let removed = remove_blocked_entries_in_dir(&base);
        assert_eq!(removed, 3); // cleo/, d3d9.dll, scripts/unknown_hack.asi
        assert!(is_folder_clean_fast(&base));
        assert!(base.join("gta_sa.exe").is_file());
        assert!(base.join("samp.dll").is_file());
        assert!(base.join("scripts/SAMPGraphicRestore.asi").is_file());
        assert!(!base.join("cleo").exists());
        assert!(!base.join("d3d9.dll").exists());
        assert!(!base.join("scripts/unknown_hack.asi").exists());

        let _ = fs::remove_dir_all(&base);
    }
}
