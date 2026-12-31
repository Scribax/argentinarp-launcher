use crate::anticheat::sha256_file;
use crate::config::is_allowed_launcher_update_url;
use crate::sync::LauncherUpdateInfo;
use serde::Serialize;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};

const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
const OLD_SUFFIX: &str = ".old";
const NEW_SUFFIX: &str = ".new";
const UPDATE_ZIP_NAME: &str = ".arp_launcher_update.zip";
const MAX_ZIP_BYTES: u64 = 50 * 1024 * 1024; // 50 MB tope de seguridad

static UPDATING: AtomicBool = AtomicBool::new(false);

pub fn is_updating() -> bool {
    UPDATING.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, Serialize)]
pub struct SelfUpdateProgress {
    pub stage: String, // "downloading" | "verifying" | "installing" | "restarting" | "error"
    pub percent: u8,
    pub detail: String,
    pub done: bool,
    pub ok: bool,
    /// Si falla por falta de permisos en la carpeta del .exe, la UI ofrece bajar el .zip en el navegador
    pub fallback_browser: bool,
}

impl SelfUpdateProgress {
    fn step(stage: &str, percent: u8, detail: impl Into<String>) -> Self {
        Self {
            stage: stage.into(),
            percent,
            detail: detail.into(),
            done: false,
            ok: true,
            fallback_browser: false,
        }
    }

    pub fn err(detail: impl Into<String>, fallback_browser: bool) -> Self {
        Self {
            stage: "error".into(),
            percent: 0,
            detail: detail.into(),
            done: true,
            ok: false,
            fallback_browser,
        }
    }
}

struct UpdateGuard;
impl Drop for UpdateGuard {
    fn drop(&mut self) {
        UPDATING.store(false, Ordering::SeqCst);
    }
}

/// Llamar bien al inicio de main() (ANTES de tomar el mutex de instancia unica y WebView2):
/// 1. Si nos lanzaron con `--wait-pid <pid>`, espera hasta 5s a que cierre el launcher anterior.
/// 2. Borra `ArgentinaRP-Launcher.exe.old` y temporales de una actualizacion previa.
pub fn handle_post_update_startup() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--wait-pid") {
        if let Some(pid_str) = args.get(pos + 1) {
            if let Ok(pid) = pid_str.parse::<u32>() {
                if pid != 0 && pid != std::process::id() {
                    unsafe {
                        let h = OpenProcess(SYNCHRONIZE_ACCESS, 0, pid);
                        if !h.is_null() {
                            WaitForSingleObject(h, 5000);
                            CloseHandle(h);
                        }
                    }
                }
            }
        }
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old_exe = with_appended_suffix(&exe, OLD_SUFFIX);
    for _ in 0..10 {
        if !old_exe.exists() {
            break;
        }
        if fs::remove_file(&old_exe).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    if let Some(dir) = exe.parent() {
        let _ = fs::remove_file(dir.join(UPDATE_ZIP_NAME));
        let _ = fs::remove_file(with_appended_suffix(&exe, NEW_SUFFIX));
        let wv_old = dir.join("WebView2Loader.dll.old");
        if wv_old.exists() {
            let _ = fs::remove_file(&wv_old);
        }
    }
}

fn with_appended_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Descarga el .zip oficial del launcher, verifica SHA-256, extrae el nuevo .exe,
/// reemplaza el ejecutable actual en caliente (rename nativo NTFS, sin cmd/bat)
/// y devuelve la ruta lista para relanzar (despues de soltar el mutex de instancia unica).
pub fn prepare_and_apply_update<F: Fn(SelfUpdateProgress)>(
    info: &LauncherUpdateInfo,
    on_progress: F,
) -> Result<PathBuf, ()> {
    if UPDATING.swap(true, Ordering::SeqCst) {
        return Err(());
    }
    let _guard = UpdateGuard;

    if !is_allowed_launcher_update_url(&info.url) {
        on_progress(SelfUpdateProgress::err(
            "La URL de actualización no pertenece al servidor oficial.",
            true,
        ));
        return Err(());
    }
    if info.sha256.trim().len() != 64 {
        on_progress(SelfUpdateProgress::err(
            "Falta la verificación SHA-256 de la actualización en el servidor. Descargalo desde el navegador.",
            true,
        ));
        return Err(());
    }

    let exe_path = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            on_progress(SelfUpdateProgress::err(
                format!("No se pudo determinar la ubicación del launcher ({}).", e),
                true,
            ));
            return Err(());
        }
    };
    let Some(exe_dir) = exe_path.parent() else {
        on_progress(SelfUpdateProgress::err("Carpeta del launcher inválida.", true));
        return Err(());
    };

    // Comprobar permiso de escritura en la carpeta del .exe antes de bajar nada
    let probe = exe_dir.join(format!(".arp_upd_probe_{}", std::process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
        }
        Err(_) => {
            on_progress(SelfUpdateProgress::err(
                "Windows no permite escribir en la carpeta del launcher (ej. Archivos de programa). Se abrirá la descarga manual.",
                true,
            ));
            return Err(());
        }
    }

    let zip_path = exe_dir.join(UPDATE_ZIP_NAME);
    on_progress(SelfUpdateProgress::step(
        "downloading",
        10,
        format!("Descargando launcher v{}...", info.latest_version),
    ));

    let agent = ureq::AgentBuilder::new()
        .user_agent("ArgentinaRP-Launcher")
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .build();

    let resp = match agent.get(&info.url).call() {
        Ok(r) => r,
        Err(e) => {
            on_progress(SelfUpdateProgress::err(
                format!("No se pudo descargar la actualización ({}).", e),
                false,
            ));
            return Err(());
        }
    };

    let content_len = resp
        .header("Content-Length")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if content_len > MAX_ZIP_BYTES {
        on_progress(SelfUpdateProgress::err("El paquete de actualización supera el tamaño esperado.", true));
        return Err(());
    }

    let mut out = match File::create(&zip_path) {
        Ok(f) => f,
        Err(e) => {
            on_progress(SelfUpdateProgress::err(
                format!("No se pudo guardar el paquete de actualización ({}).", e),
                true,
            ));
            return Err(());
        }
    };

    let mut reader = resp.into_reader().take(MAX_ZIP_BYTES + 1);
    let mut buf = [0u8; 65536];
    let mut downloaded: u64 = 0;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                downloaded += n as u64;
                if downloaded > MAX_ZIP_BYTES {
                    drop(out);
                    let _ = fs::remove_file(&zip_path);
                    on_progress(SelfUpdateProgress::err("El paquete de actualización es demasiado grande.", true));
                    return Err(());
                }
                if let Err(e) = out.write_all(&buf[..n]) {
                    drop(out);
                    let _ = fs::remove_file(&zip_path);
                    on_progress(SelfUpdateProgress::err(
                        format!("Error escribiendo la actualización ({}).", e),
                        false,
                    ));
                    return Err(());
                }
                if content_len > 0 {
                    let pct = (10 + ((downloaded * 60) / content_len).min(60)) as u8;
                    on_progress(SelfUpdateProgress::step(
                        "downloading",
                        pct,
                        format!("Descargando launcher v{} ({}%)...", info.latest_version, pct),
                    ));
                }
            }
            Err(e) => {
                drop(out);
                let _ = fs::remove_file(&zip_path);
                on_progress(SelfUpdateProgress::err(
                    format!("La descarga se cortó a mitad ({}). Reintentá.", e),
                    false,
                ));
                return Err(());
            }
        }
    }
    let _ = out.flush();
    drop(out);

    on_progress(SelfUpdateProgress::step(
        "verifying",
        75,
        "Verificando firma SHA-256 de la actualización...",
    ));

    match sha256_file(&zip_path) {
        Ok(got) if got.eq_ignore_ascii_case(info.sha256.trim()) => {}
        Ok(_) => {
            let _ = fs::remove_file(&zip_path);
            on_progress(SelfUpdateProgress::err(
                "El paquete llegó dañado (no coincide el SHA-256). Reintentá.",
                false,
            ));
            return Err(());
        }
        Err(e) => {
            let _ = fs::remove_file(&zip_path);
            on_progress(SelfUpdateProgress::err(
                format!("No se pudo verificar la actualización ({}).", e),
                false,
            ));
            return Err(());
        }
    }

    on_progress(SelfUpdateProgress::step(
        "installing",
        85,
        format!("Instalando launcher v{}...", info.latest_version),
    ));

    let new_exe_path = with_appended_suffix(&exe_path, NEW_SUFFIX);
    if let Err(e) = extract_launcher_from_zip(&zip_path, &new_exe_path, exe_dir) {
        let _ = fs::remove_file(&zip_path);
        let _ = fs::remove_file(&new_exe_path);
        on_progress(SelfUpdateProgress::err(e, true));
        return Err(());
    }
    let _ = fs::remove_file(&zip_path);

    if let Err(e) = swap_executable_atomically(&exe_path, &new_exe_path) {
        let _ = fs::remove_file(&new_exe_path);
        on_progress(SelfUpdateProgress::err(e, true));
        return Err(());
    }

    on_progress(SelfUpdateProgress {
        stage: "restarting".into(),
        percent: 100,
        detail: format!("Actualizado a v{}. Reiniciando launcher...", info.latest_version),
        done: true,
        ok: true,
        fallback_browser: false,
    });
    Ok(exe_path)
}

fn extract_launcher_from_zip(zip_path: &Path, new_exe_dest: &Path, exe_dir: &Path) -> Result<(), String> {
    let f = File::open(zip_path).map_err(|e| format!("No se pudo abrir el .zip ({}).", e))?;
    let mut archive = zip::ZipArchive::new(f).map_err(|e| format!("El .zip es inválido ({}).", e))?;

    let mut found_exe = false;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| format!("Entrada .zip inválida ({}).", e))?;
        if entry.is_dir() {
            continue;
        }
        let base = entry
            .name()
            .replace('\\', "/")
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_string();

        if base.eq_ignore_ascii_case("ArgentinaRP-Launcher.exe") {
            let mut dst = File::create(new_exe_dest)
                .map_err(|e| format!("No se pudo extraer el nuevo ejecutable ({}).", e))?;
            std::io::copy(&mut entry, &mut dst)
                .map_err(|e| format!("Error copiando el nuevo ejecutable ({}).", e))?;
            // A disco antes del rename: un corte de luz no debe dejar un .exe vacio
            dst.sync_all()
                .map_err(|e| format!("Error guardando el nuevo ejecutable ({}).", e))?;
            found_exe = true;
        } else if base.eq_ignore_ascii_case("WebView2Loader.dll") {
            // Actualizar WebView2Loader.dll solo si no existe (si esta cargada en memoria se mantiene)
            let wv_dst = exe_dir.join("WebView2Loader.dll");
            if !wv_dst.exists() {
                if let Ok(mut dst) = File::create(&wv_dst) {
                    if std::io::copy(&mut entry, &mut dst).is_err() {
                        drop(dst);
                        let _ = fs::remove_file(&wv_dst);
                    }
                }
            }
        }
    }

    if !found_exe {
        return Err("El paquete descargado no contiene ArgentinaRP-Launcher.exe.".into());
    }
    Ok(())
}

/// Reemplazo atomico nativo en Windows:
/// 1. Renombra el .exe en ejecucion -> .exe.old (permitido por NTFS incluso con la imagen mapeada).
/// 2. Renombra el .exe.new -> .exe.
/// 3. Si falla el paso 2, restaura .exe.old -> .exe para nunca dejar al usuario sin ejecutable.
pub fn swap_executable_atomically(current_exe: &Path, new_exe: &Path) -> Result<(), String> {
    let old_exe = with_appended_suffix(current_exe, OLD_SUFFIX);
    if old_exe.exists() {
        let _ = fs::remove_file(&old_exe);
    }
    fs::rename(current_exe, &old_exe).map_err(|e| {
        format!(
            "No se pudo preparar el reemplazo del ejecutable ({}). Cerrá otras copias o descargalo manualmente.",
            e
        )
    })?;
    if let Err(e) = fs::rename(new_exe, current_exe) {
        let _ = fs::rename(&old_exe, current_exe);
        return Err(format!("No se pudo instalar el nuevo ejecutable ({}).", e));
    }
    Ok(())
}

/// Lanza el ejecutable actualizado pasandole nuestro PID para que espere nuestro cierre y borre `.old`.
/// Si no arranca o se cierra enseguida (antivirus, .exe roto) devuelve error para volver atras.
pub fn spawn_restarted_launcher(exe_path: &Path, version: &str) -> Result<(), String> {
    let mut child = Command::new(exe_path)
        .arg("--wait-pid")
        .arg(std::process::id().to_string())
        .arg("--updated-to")
        .arg(version)
        .spawn()
        .map_err(|e| format!("No se pudo abrir el launcher nuevo ({}).", e))?;
    // El nuevo espera a que cerremos (hasta 5 s): si a los 1,5 s ya termino, fallo
    std::thread::sleep(Duration::from_millis(1500));
    match child.try_wait() {
        Ok(Some(status)) => Err(format!("El launcher nuevo se cerró al abrirse ({}).", status)),
        _ => Ok(()),
    }
}

/// Restaura `.exe.old` cuando el launcher nuevo no arranco
pub fn rollback_update(exe_path: &Path) -> Result<(), String> {
    let old_exe = with_appended_suffix(exe_path, OLD_SUFFIX);
    if !old_exe.is_file() {
        return Err("No quedó copia de la versión anterior.".into());
    }
    if exe_path.exists() {
        fs::rename(exe_path, with_appended_suffix(exe_path, NEW_SUFFIX))
            .map_err(|e| format!("No se pudo apartar el launcher nuevo ({}).", e))?;
    }
    fs::rename(&old_exe, exe_path).map_err(|e| format!("No se pudo restaurar el launcher anterior ({}).", e))
}

/// Version a la que se acaba de actualizar esta ejecucion (corta bucles de actualizacion)
pub fn updated_to_arg() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let pos = args.iter().position(|a| a == "--updated-to")?;
    args.get(pos + 1).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    #[test]
    fn extracts_and_swaps_atomically_with_rollback_safety() {
        let base = std::env::temp_dir().join(format!("arp_selfupd_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let cur = base.join("ArgentinaRP-Launcher.exe");
        fs::write(&cur, b"OLD_BIN_V1").unwrap();

        let zip_p = base.join("upd.zip");
        {
            let f = File::create(&zip_p).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            zw.start_file("ArgentinaRP-Launcher.exe", opts).unwrap();
            zw.write_all(b"NEW_BIN_V2").unwrap();
            zw.start_file("WebView2Loader.dll", opts).unwrap();
            zw.write_all(b"WV2_DLL").unwrap();
            zw.finish().unwrap();
        }

        let new_p = with_appended_suffix(&cur, NEW_SUFFIX);
        extract_launcher_from_zip(&zip_p, &new_p, &base).unwrap();
        swap_executable_atomically(&cur, &new_p).unwrap();

        assert_eq!(fs::read(&cur).unwrap(), b"NEW_BIN_V2");
        assert_eq!(fs::read(with_appended_suffix(&cur, OLD_SUFFIX)).unwrap(), b"OLD_BIN_V1");
        assert_eq!(fs::read(base.join("WebView2Loader.dll")).unwrap(), b"WV2_DLL");

        rollback_update(&cur).unwrap();
        assert_eq!(fs::read(&cur).unwrap(), b"OLD_BIN_V1");

        let _ = fs::remove_dir_all(&base);
    }
}
