#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod anticheat;
mod config;
mod data_download;
mod ipc;
mod overlay;
mod samp_query;
mod self_update;
mod sync;

use crate::anticheat::{scan_gta_directory, AnticheatReport};
use crate::config::{
    app_data_dir, find_companion_file, mods_dir, pc_manifest_sha, synced_launcher_html, ui_cache_ready, webview_data_dir,
    LauncherConfig, SERVER_HOST, SERVER_PORT,
};
use crate::data_download::{
    check_data_pack, is_downloading as is_data_downloading, request_cancel as cancel_data_download,
    request_pause as pause_data_download, run_download_pipeline, DataDownloadProgress, DataPackInfo,
};
use crate::ipc::{IpcEvent, IpcServer, IpcSession};
use crate::overlay::{OverlayAction, OverlayManager};
use crate::samp_query::{query_samp_server, ServerStatus};
use crate::self_update::{
    handle_post_update_startup, is_updating as is_self_updating, prepare_and_apply_update,
    rollback_update, spawn_restarted_launcher, updated_to_arg, SelfUpdateProgress,
};
use crate::sync::{
    fetch_news, is_syncing, latest_launcher_update, seed_local_ui_if_present, sync_all,
    LauncherUpdateInfo, SyncProgress, GAME_RUNNING, LAUNCHER_OUTDATED,
};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Threading::{CreateMutexW, OpenProcess, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsIconic, MessageBoxW, SetForegroundWindow, ShowWindow, MB_ICONERROR, MB_OK,
    MB_SETFOREGROUND, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL,
};
use wry::WebViewBuilder;

const LAUNCHER_HTML: &str = include_str!("launcher_ui.html");
const WINDOW_TITLE: &str = "Argentina Roleplay";
// .zip (exe + WebView2Loader.dll) publicado y compilado con MSVC en GitHub Releases
const LAUNCHER_DOWNLOAD_URL: &str =
    "https://github.com/Scribax/argentinarp-launcher/releases/latest/download/ArgentinaRP-Launcher.zip";
const SINGLE_INSTANCE_MUTEX: &str = "Local\\ArgentinaRP_Core_SingleInstance";
const WEBVIEW2_URL: &str = "https://developer.microsoft.com/microsoft-edge/webview2/";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
const WAIT_TIMEOUT_CODE: u32 = 0x0000_0102;
const INFINITE_WAIT: u32 = 0xFFFF_FFFF;

#[derive(Debug, Clone)]
enum AppEvent {
    LauncherMsg(String),
    StatusReady(ServerStatus),
    AnticheatReady(AnticheatReport),
    SyncUpdate(SyncProgress),
    LaunchResult(Result<u32, String>),
    GameExited(u32),
    Ipc(IpcEvent),
    Overlay(OverlayAction),
    TickOverlay,
    CreateOverlays,
    /// Novedades (json, es_copia_guardada)
    NewsReady(Option<(serde_json::Value, bool)>),
    DataPackReady(DataPackInfo),
    DataDownloadUpdate(DataDownloadProgress),
    SelfUpdateStatus(SelfUpdateProgress),
    /// (exe actualizado, version nueva)
    SelfUpdateReadyRestart(PathBuf, String),
    /// Toco Jugar con un launcher viejo: se actualiza antes de entrar
    PlayNeedsUpdate,
}

static SINGLE_INSTANCE_MUTEX_HANDLE: AtomicIsize = AtomicIsize::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// %LOCALAPPDATA%\ArgentinaRP\launcher.log
fn log_line(msg: &str) {
    let path = app_data_dir().join("launcher.log");
    // Evitar que crezca sin limite
    if std::fs::metadata(&path).map(|m| m.len() > 1_000_000).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{}] {}", secs, msg);
    }
}

fn message_box(msg: &str) {
    let text = wide(msg);
    let caption = wide(WINDOW_TITLE);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

fn fatal(msg: &str) -> ! {
    log_line(&format!("FATAL: {}", msg));
    message_box(msg);
    std::process::exit(1);
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "error desconocido".into());
        log_line(&format!("PANIC en {}: {}", loc, payload));
        message_box(&format!(
            "El launcher se cerro por un error inesperado:\n\n{}\n\nDetalle guardado en:\n{}",
            payload,
            app_data_dir().join("launcher.log").display()
        ));
    }));
}

/// Instancia unica: si ya hay un launcher abierto, traer su ventana al frente y salir.
fn ensure_single_instance() {
    let name = wide(SINGLE_INSTANCE_MUTEX);
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if !h.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
            let title = wide(WINDOW_TITLE);
            let w = FindWindowW(std::ptr::null(), title.as_ptr());
            if !w.is_null() {
                if IsIconic(w) != 0 {
                    ShowWindow(w, SW_RESTORE);
                }
                ShowWindow(w, SW_SHOW);
                SetForegroundWindow(w);
            }
            std::process::exit(0);
        }
        SINGLE_INSTANCE_MUTEX_HANDLE.store(h as isize, Ordering::SeqCst);
    }
}

fn release_single_instance() {
    let h = SINGLE_INSTANCE_MUTEX_HANDLE.swap(0, Ordering::SeqCst);
    if h != 0 {
        unsafe {
            CloseHandle(h as _);
        }
    }
}

fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let h = OpenProcess(SYNCHRONIZE_ACCESS, 0, pid);
        if h.is_null() {
            return false;
        }
        let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT_CODE;
        CloseHandle(h);
        alive
    }
}

/// Hilo que espera a que gta_sa.exe termine y avisa con GameExited
fn watch_game_process(pid: u32, proxy: tao::event_loop::EventLoopProxy<AppEvent>) {
    std::thread::spawn(move || unsafe {
        let h = OpenProcess(SYNCHRONIZE_ACCESS, 0, pid);
        if h.is_null() {
            let _ = proxy.send_event(AppEvent::GameExited(pid));
            return;
        }
        WaitForSingleObject(h, INFINITE_WAIT);
        CloseHandle(h);
        let _ = proxy.send_event(AppEvent::GameExited(pid));
    });
}

fn spawn_sync(cfg: LauncherConfig, proxy: tao::event_loop::EventLoopProxy<AppEvent>) {
    std::thread::spawn(move || {
        sync_all(&cfg, false, |prog| {
            if prog.done && !prog.ok {
                log_line(&format!("sync: {}", prog.detail));
            }
            let _ = proxy.send_event(AppEvent::SyncUpdate(prog));
        });
    });
}

fn spawn_self_update(info: LauncherUpdateInfo, proxy: tao::event_loop::EventLoopProxy<AppEvent>) {
    std::thread::spawn(move || {
        if let Ok(exe_path) = prepare_and_apply_update(&info, |prog| {
            let _ = proxy.send_event(AppEvent::SelfUpdateStatus(prog));
        }) {
            let _ = proxy.send_event(AppEvent::SelfUpdateReadyRestart(exe_path, info.latest_version.clone()));
        }
    });
}

fn spawn_news(proxy: tao::event_loop::EventLoopProxy<AppEvent>) {
    std::thread::spawn(move || {
        let _ = proxy.send_event(AppEvent::NewsReady(fetch_news()));
    });
}

fn spawn_check_data_pack(cfg: LauncherConfig, proxy: tao::event_loop::EventLoopProxy<AppEvent>) {
    std::thread::spawn(move || {
        let info = check_data_pack(&cfg);
        let _ = proxy.send_event(AppEvent::DataPackReady(info));
    });
}

/// Abre un enlace en el navegador del sistema. Solo https (la UI no puede lanzar otra cosa).
fn open_url(url: &str) {
    if !url.starts_with("https://") || url.len() > 2048 || url.chars().any(|c| c.is_control() || c == ' ' || c == '"') {
        log_line(&format!("Enlace rechazado: {:.120}", url));
        return;
    }
    let verb = wide("open");
    let target = wide(url);
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Mensaje claro segun el codigo de salida de arp_bootstrap.exe
fn bootstrap_error(code: Option<i32>, stderr: &str) -> String {
    match code {
        Some(3) => "No se encontró gta_sa.exe. Revisá la carpeta del juego en Ajustes.".into(),
        Some(4) => "No se encontró samp.dll. Instalá SA-MP 0.3.7-R5 en la carpeta del juego.".into(),
        Some(5) => "Falta arp_client.dll. Puede que el antivirus lo haya borrado: volvé a abrir el launcher.".into(),
        Some(6) => format!(
            "Windows no dejó abrir GTA San Andreas. Probá ejecutar el launcher como administrador. ({})",
            stderr
        ),
        Some(7) | Some(8) => format!(
            "No se pudo cargar el cliente en el juego. Revisá que el antivirus no lo bloquee y reintentá. ({})",
            stderr
        ),
        _ if !stderr.is_empty() => stderr.to_string(),
        _ => format!("No se pudo iniciar el juego (código {:?}).", code),
    }
}

fn eval_json_call(wv: &wry::WebView, fn_name: &str, payload: &serde_json::Value) {
    if let Ok(s) = serde_json::to_string(payload) {
        let js = format!("window.ARPLauncher && window.ARPLauncher.{}({});", fn_name, s);
        let _ = wv.evaluate_script(&js);
    }
}

fn eval_session(wv: &wry::WebView, playing: bool, pill: &str, footer: &str) {
    let p_json = serde_json::to_string(pill).unwrap_or_else(|_| "\"\"".into());
    let f_json = serde_json::to_string(footer).unwrap_or_else(|_| "\"\"".into());
    let js = format!(
        "window.ARPLauncher && window.ARPLauncher.applySession({}, {}, {});",
        if playing { "true" } else { "false" },
        p_json,
        f_json
    );
    let _ = wv.evaluate_script(&js);
}

fn main() {
    install_panic_hook();
    handle_post_update_startup();
    ensure_single_instance();
    log_line(&format!("=== Launcher v{} iniciado ===", env!("CARGO_PKG_VERSION")));

    // Sin WebView2 Runtime no hay interfaz posible: decirlo claro en vez de cerrarse en silencio
    if let Err(e) = wry::webview_version() {
        fatal(&format!(
            "Falta Microsoft Edge WebView2 Runtime, necesario para abrir el launcher.\n\n\
             Descargalo gratis (\"Evergreen Bootstrapper\") desde:\n{}\n\n\
             Instalalo y volvé a abrir Argentina Roleplay.\n\n(Detalle: {})",
            WEBVIEW2_URL, e
        ));
    }

    // Compartir carpeta limpia de WebView2 para Launcher + Overlays
    std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", webview_data_dir());

    // Asegurar que la UI compartida local este sembrada antes de crear los overlays
    let _ = seed_local_ui_if_present();

    let cfg = Arc::new(Mutex::new(LauncherConfig::load()));
    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Iniciar servidor IPC local autenticado para arp_client.dll
    // (si quedo una partida abierta de antes, con el mismo puerto y token)
    let resumed = IpcSession::load();
    let ipc_proxy = proxy.clone();
    let ipc = match IpcServer::start(resumed.as_ref(), move |ev| {
        let _ = ipc_proxy.send_event(AppEvent::Ipc(ev));
    }) {
        Ok(s) => Arc::new(s),
        Err(e) => fatal(&format!(
            "No se pudo abrir el canal local con el juego (127.0.0.1).\n\
             Revisá que el firewall o el antivirus no bloqueen el launcher.\n\n(Detalle: {})",
            e
        )),
    };

    // Ventana principal del Launcher
    let main_win = match WindowBuilder::new()
        .with_title(WINDOW_TITLE)
        .with_inner_size(LogicalSize::new(1120.0, 680.0))
        .with_resizable(false)
        .with_decorations(false) // barra de titulo propia dentro del HTML
        .with_window_icon(
            tao::window::Icon::from_rgba(include_bytes!("../assets/window_icon_64.rgba").to_vec(), 64, 64).ok(),
        )
        .build(&event_loop)
    {
        Ok(w) => w,
        Err(e) => fatal(&format!("No se pudo crear la ventana del launcher.\n\n(Detalle: {})", e)),
    };

    let msg_proxy = proxy.clone();
    // Interfaz sincronizada desde vps3 si esta verificada; si no, la que va dentro del .exe
    let synced_html = synced_launcher_html();
    // Con UI sincronizada: si no manda "init" a tiempo, volver a la embebida
    let mut init_deadline = synced_html.as_ref().map(|_| Instant::now() + Duration::from_secs(6));

    let main_wv = match WebViewBuilder::new()
        .with_html(synced_html.as_deref().unwrap_or(LAUNCHER_HTML))
        .with_background_color((7, 9, 12, 255)) // sin flash blanco mientras carga
        .with_ipc_handler(move |req| {
            let _ = msg_proxy.send_event(AppEvent::LauncherMsg(req.body().to_string()));
        })
        .build(&main_win)
    {
        Ok(wv) => wv,
        Err(e) => fatal(&format!(
            "No se pudo iniciar WebView2 (la interfaz del launcher).\n\n\
             Reinstalá Microsoft Edge WebView2 Runtime desde:\n{}\n\n(Detalle: {})",
            WEBVIEW2_URL, e
        )),
    };

    // Los overlays (dos WebView2 mas) se crean despues de pintar la ventana principal
    let mut overlay_mgr: Option<OverlayManager> = None;

    // Hilo de sondeo liviano del servidor SA-MP cada 12 segundos
    {
        let p = proxy.clone();
        std::thread::spawn(move || loop {
            let st = query_samp_server(SERVER_HOST, SERVER_PORT);
            let _ = p.send_event(AppEvent::StatusReady(st));
            std::thread::sleep(Duration::from_secs(12));
        });
    }

    // Hilo de sincronizacion de posicion/foco del Overlay cada 50ms
    {
        let p = proxy.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(50));
            if p.send_event(AppEvent::TickOverlay).is_err() {
                break;
            }
        });
    }

    let mut launching = false;
    let mut game_pid: Option<u32> = resumed.map(|s| s.pid);
    let mut is_playing = game_pid.is_some();
    // Ventana del juego informada por el cliente (puede llegar antes de crear los overlays)
    let mut gta_hwnd: Option<isize> = None;
    if let Some(pid) = game_pid {
        log_line(&format!("Juego ya abierto (PID {}): se retoma la sesion en el puerto {}", pid, ipc.port));
        GAME_RUNNING.store(true, Ordering::SeqCst);
        ipc.save_session(pid);
        watch_game_process(pid, proxy.clone());
    }

    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;

        // Cerrar el launcher con el juego abierto deja a GTA sin HUD ni menus: minimizar
        let game_open = is_playing || launching;
        let request_close = |control_flow: &mut ControlFlow| {
            if is_self_updating() {
                // Cerrar a mitad del reemplazo del .exe podria dejar al jugador sin launcher
                main_win.set_minimized(true);
            } else if game_open {
                main_win.set_minimized(true);
                eval_session(
                    &main_wv,
                    true,
                    "En partida",
                    "El launcher queda minimizado mientras jugás (maneja el HUD y los menús). Cerrá el juego primero.",
                );
            } else {
                if is_data_downloading() {
                    pause_data_download();
                    std::thread::sleep(Duration::from_millis(200));
                }
                *control_flow = ControlFlow::Exit;
            }
        };

        match event {
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } if window_id == main_win.id() => {
                request_close(control_flow);
            }

            Event::UserEvent(AppEvent::CreateOverlays) => {
                if overlay_mgr.is_none() {
                    match OverlayManager::create(target, proxy.clone(), AppEvent::Overlay) {
                        Ok(mut m) => {
                            if let Some(h) = gta_hwnd {
                                m.attach_gta_hwnd(h);
                            }
                            overlay_mgr = Some(m);
                        }
                        Err(e) => log_line(&format!("ERROR creando overlays: {}", e)),
                    }
                }
            }

            Event::UserEvent(AppEvent::NewsReady(news)) => {
                let v = match news {
                    Some((data, cached)) => serde_json::json!({ "data": data, "cached": cached }),
                    None => serde_json::Value::Null,
                };
                eval_json_call(&main_wv, "applyNews", &v);
            }

            Event::UserEvent(AppEvent::DataPackReady(info)) => {
                if let Ok(v) = serde_json::to_value(&info) {
                    eval_json_call(&main_wv, "applyDataPack", &v);
                }
            }

            Event::UserEvent(AppEvent::DataDownloadUpdate(prog)) => {
                if prog.done && !prog.ok && prog.stage == "error" {
                    log_line(&format!("data_download: {}", prog.detail));
                }
                if let Ok(v) = serde_json::to_value(&prog) {
                    eval_json_call(&main_wv, "applyDataDownload", &v);
                }
                if prog.done && prog.ok && !prog.installed_dir.is_empty() {
                    let snap = {
                        let mut c = cfg.lock().unwrap();
                        c.gta_dir = prog.installed_dir.clone();
                        let _ = c.save();
                        c.clone()
                    };
                    if let Ok(cv) = serde_json::to_value(&snap) {
                        eval_json_call(&main_wv, "applyConfig", &cv);
                    }
                    let p = proxy.clone();
                    let dir = snap.gta_dir.clone();
                    std::thread::spawn(move || {
                        let rep = scan_gta_directory(&dir);
                        let _ = p.send_event(AppEvent::AnticheatReady(rep));
                    });
                    spawn_check_data_pack(snap, proxy.clone());
                } else if !prog.active {
                    spawn_check_data_pack(cfg.lock().unwrap().clone(), proxy.clone());
                }
            }

            Event::UserEvent(AppEvent::TickOverlay) => {
                if init_deadline.is_some_and(|d| Instant::now() > d) {
                    init_deadline = None;
                    log_line("launcher.html sincronizado no respondio: se usa la interfaz embebida");
                    let _ = main_wv.load_html(LAUNCHER_HTML);
                }
                if let Some(ov) = overlay_mgr.as_mut() {
                    ov.sync_geometry_and_visibility();
                }
            }

            Event::UserEvent(AppEvent::StatusReady(st)) => {
                if let Ok(v) = serde_json::to_value(&st) {
                    eval_json_call(&main_wv, "applyStatus", &v);
                }
            }

            Event::UserEvent(AppEvent::AnticheatReady(rep)) => {
                if let Ok(v) = serde_json::to_value(&rep) {
                    eval_json_call(&main_wv, "applyAnticheat", &v);
                }
            }

            Event::UserEvent(AppEvent::SyncUpdate(prog)) => {
                if prog.done {
                    // Recargar overlays si la UI cambio (primera ejecucion: se crearon sin archivos).
                    // Jugando solo si no hay un menu abierto, para no cortarle nada al jugador.
                    if let Some(ov) = overlay_mgr.as_ref() {
                        let in_game = is_playing || launching;
                        if !in_game || (prog.ui_updated && !ov.is_modal_active()) {
                            ov.reload_ui();
                        }
                    }
                    let _ = main_wv.evaluate_script(&format!(
                        "window.ARPLauncher && window.ARPLauncher.applyUiReady({});",
                        ui_cache_ready()
                    ));
                    if let Some(upd) = latest_launcher_update() {
                        if let Ok(uv) = serde_json::to_value(&upd) {
                            eval_json_call(&main_wv, "applyLauncherUpdate", &uv);
                        }
                    }
                }
                if let Ok(v) = serde_json::to_value(&prog) {
                    eval_json_call(&main_wv, "applySync", &v);
                }
            }

            Event::UserEvent(AppEvent::SelfUpdateStatus(prog)) => {
                if prog.done && !prog.ok {
                    log_line(&format!("self_update: {}", prog.detail));
                    if prog.fallback_browser {
                        open_url(LAUNCHER_DOWNLOAD_URL);
                    }
                }
                if let Ok(v) = serde_json::to_value(&prog) {
                    eval_json_call(&main_wv, "applySelfUpdate", &v);
                }
            }

            Event::UserEvent(AppEvent::SelfUpdateReadyRestart(exe_path, version)) => {
                log_line(&format!("Launcher actualizado en {}. Reiniciando...", exe_path.display()));
                release_single_instance();
                match spawn_restarted_launcher(&exe_path, &version) {
                    Ok(()) => *control_flow = ControlFlow::Exit,
                    Err(e) => {
                        log_line(&format!("ERROR relanzando launcher: {}", e));
                        ensure_single_instance();
                        let msg = match rollback_update(&exe_path) {
                            Ok(()) => format!("{} Se dejó la versión anterior: descargá el .zip nuevo.", e),
                            Err(r) => format!("{} {} Descargá el .zip nuevo.", e, r),
                        };
                        let _ = proxy.send_event(AppEvent::SelfUpdateStatus(SelfUpdateProgress::err(msg, true)));
                    }
                }
            }

            Event::UserEvent(AppEvent::PlayNeedsUpdate) => {
                launching = false;
                eval_session(
                    &main_wv,
                    false,
                    "Actualizando launcher",
                    "Hay una versión nueva del launcher: se actualiza antes de entrar. Cuando reinicie, tocá Jugar.",
                );
                match latest_launcher_update().filter(|u| u.available) {
                    // Ya se actualizo a esa version y sigue viejo (.zip mal publicado): no repetir en bucle
                    Some(info) if updated_to_arg().as_deref() == Some(info.latest_version.as_str()) => {
                        let _ = proxy.send_event(AppEvent::SelfUpdateStatus(SelfUpdateProgress::err(
                            "La actualización automática no dejó la versión nueva. Descargá el .zip y reemplazá el launcher.",
                            true,
                        )));
                    }
                    Some(info) => spawn_self_update(info, proxy.clone()),
                    None => {
                        let _ = proxy.send_event(AppEvent::SelfUpdateStatus(SelfUpdateProgress::err(
                            "Hay una versión nueva del launcher. Descargá el .zip para poder jugar.",
                            true,
                        )));
                    }
                }
            }

            Event::UserEvent(AppEvent::LaunchResult(res)) => {
                launching = false;
                match res {
                    Ok(pid) => {
                        is_playing = true;
                        if pid != 0 {
                            game_pid = Some(pid);
                            ipc.save_session(pid);
                            watch_game_process(pid, proxy.clone());
                        }
                        log_line(&format!("GTA SA iniciado (PID {})", pid));
                        eval_session(
                            &main_wv,
                            true,
                            &format!("En partida (PID {}) • Esperando cliente", pid),
                            "GTA SA iniciado con arp_client.dll y Anticheat oficial.",
                        );
                    }
                    Err(err) => {
                        is_playing = false;
                        game_pid = None;
                        GAME_RUNNING.store(false, Ordering::SeqCst);
                        log_line(&format!("Error al iniciar: {}", err));
                        eval_session(&main_wv, false, "Error al iniciar", &err);
                        eval_json_call(&main_wv, "applyLaunchError", &serde_json::Value::String(err));
                    }
                }
            }

            Event::UserEvent(AppEvent::GameExited(pid)) => {
                if game_pid == Some(pid) {
                    game_pid = None;
                    gta_hwnd = None;
                    IpcSession::clear();
                    is_playing = false;
                    GAME_RUNNING.store(false, Ordering::SeqCst);
                    if let Some(ov) = overlay_mgr.as_mut() {
                        ov.detach_and_hide();
                    }
                    log_line(&format!("GTA SA cerrado (PID {})", pid));
                    eval_session(
                        &main_wv,
                        false,
                        "En espera",
                        "Sesion de GTA SA finalizada. Listo para volver a jugar.",
                    );
                    // Aplicar actualizaciones del cliente PC que quedaron pendientes por estar jugando
                    spawn_sync(cfg.lock().unwrap().clone(), proxy.clone());
                }
            }

            Event::UserEvent(AppEvent::Ipc(ipc_ev)) => match ipc_ev {
                IpcEvent::ClientReady(ver) => {
                    is_playing = true;
                    eval_session(
                        &main_wv,
                        true,
                        &format!("Conectado ({}) • Overlay HTML listo", ver),
                        "Cliente oficial verificado. Interfaz HTML compartida activa.",
                    );
                }
                IpcEvent::GtaHwnd(hwnd) => {
                    gta_hwnd = Some(hwnd);
                    if let Some(ov) = overlay_mgr.as_mut() {
                        ov.attach_gta_hwnd(hwnd);
                    }
                }
                IpcEvent::UiPayload(json) => {
                    if let Some(ov) = overlay_mgr.as_mut() {
                        ov.handle_ui_json(&json);
                    }
                }
                IpcEvent::ModalEsc => {
                    if let Some(ov) = overlay_mgr.as_mut() {
                        ov.close_modal_visual();
                    }
                    ipc.send_cmd("/_ui close");
                    ipc.set_cursor(0);
                    ipc.focus_game();
                }
                IpcEvent::AcVerified(ok, msg) => {
                    let pill = if ok {
                        "Anticheat Verificado ✓"
                    } else {
                        "Alerta Anticheat ⚠"
                    };
                    eval_session(&main_wv, is_playing, pill, &msg);
                }
                IpcEvent::ClientDisconnected => {
                    gta_hwnd = None;
                    if let Some(ov) = overlay_mgr.as_mut() {
                        ov.detach_and_hide();
                    }
                    if game_pid.map(process_alive).unwrap_or(false) {
                        // El juego sigue vivo: no habilitar Jugar (arp_client.dll reintenta solo)
                        eval_session(
                            &main_wv,
                            true,
                            "En partida • HUD desconectado",
                            "El juego sigue abierto; reconectando el HUD...",
                        );
                    } else if !launching {
                        IpcSession::clear();
                        is_playing = false;
                        game_pid = None;
                        GAME_RUNNING.store(false, Ordering::SeqCst);
                        eval_session(
                            &main_wv,
                            false,
                            "En espera",
                            "Sesion de GTA SA finalizada. Listo para volver a jugar.",
                        );
                    }
                }
            },

            Event::UserEvent(AppEvent::Overlay(act)) => match act {
                OverlayAction::SendCmd(cmd) => {
                    ipc.send_cmd(&cmd);
                }
                OverlayAction::CloseModal => {
                    if let Some(ov) = overlay_mgr.as_mut() {
                        ov.close_modal_visual();
                    }
                    ipc.send_cmd("/_ui close");
                    ipc.set_cursor(0);
                    ipc.focus_game();
                }
            },

            Event::UserEvent(AppEvent::LauncherMsg(raw)) => {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    return;
                };
                let action = v.get("action").and_then(|a| a.as_str()).unwrap_or("");
                match action {
                    "init" => {
                        init_deadline = None;
                        spawn_news(proxy.clone());
                        let snap = cfg.lock().unwrap().clone();
                        if let Ok(cv) = serde_json::to_value(&snap) {
                            eval_json_call(&main_wv, "applyConfig", &cv);
                        }
                        let init_upd = LauncherUpdateInfo {
                            current_version: env!("CARGO_PKG_VERSION").to_string(),
                            latest_version: env!("CARGO_PKG_VERSION").to_string(),
                            url: LAUNCHER_DOWNLOAD_URL.to_string(),
                            sha256: String::new(),
                            available: false,
                        };
                        if let Ok(uv) = serde_json::to_value(&init_upd) {
                            eval_json_call(&main_wv, "applyLauncherUpdate", &uv);
                        }
                        if is_playing {
                            eval_session(
                                &main_wv,
                                true,
                                "En partida",
                                "El juego ya estaba abierto: reconectando el HUD y los menús...",
                            );
                        }
                        // Jugar se habilita con UI en cache o cuando termine la primera sync
                        let _ = main_wv.evaluate_script(&format!(
                            "window.ARPLauncher && window.ARPLauncher.applyUiReady({});",
                            ui_cache_ready()
                        ));
                        // Escaneo inicial + sync UI + consulta pc/files en segundo plano
                        let p1 = proxy.clone();
                        let dir = snap.gta_dir.clone();
                        std::thread::spawn(move || {
                            let rep = scan_gta_directory(&dir);
                            let _ = p1.send_event(AppEvent::AnticheatReady(rep));
                        });
                        spawn_sync(snap.clone(), proxy.clone());
                        spawn_check_data_pack(snap.clone(), proxy.clone());
                        let _ = proxy.send_event(AppEvent::CreateOverlays);
                    }
                    "win_drag" => {
                        let _ = main_win.drag_window();
                    }
                    "win_min" => {
                        main_win.set_minimized(true);
                    }
                    "win_close" => {
                        request_close(control_flow);
                    }
                    "open_url" => {
                        if let Some(url) = v.get("url").and_then(|x| x.as_str()) {
                            open_url(url);
                        }
                    }
                    "refresh_status" => {
                        spawn_news(proxy.clone());
                        if !is_syncing() && !is_self_updating() {
                            let snap = cfg.lock().unwrap().clone();
                            spawn_sync(snap.clone(), proxy.clone());
                            spawn_check_data_pack(snap, proxy.clone());
                        }
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            let st = query_samp_server(SERVER_HOST, SERVER_PORT);
                            let _ = p.send_event(AppEvent::StatusReady(st));
                        });
                    }
                    "set_nick" => {
                        if let Some(n) = v.get("nickname").and_then(|x| x.as_str()) {
                            let mut c = cfg.lock().unwrap();
                            c.nickname = n.trim().to_string();
                            let _ = c.save();
                        }
                    }
                    "pick_gta_dir" => {
                        if let Some(folder) = rfd::FileDialog::new()
                            .set_title("Selecciona tu carpeta de GTA San Andreas (v1.0)")
                            .pick_folder()
                        {
                            let dir_s = folder.to_string_lossy().to_string();
                            let snap = {
                                let mut c = cfg.lock().unwrap();
                                c.gta_dir = dir_s.clone();
                                let _ = c.save();
                                c.clone()
                            };
                            if let Ok(cv) = serde_json::to_value(&snap) {
                                eval_json_call(&main_wv, "applyConfig", &cv);
                            }
                            let p = proxy.clone();
                            std::thread::spawn(move || {
                                let rep = scan_gta_directory(&dir_s);
                                let _ = p.send_event(AppEvent::AnticheatReady(rep));
                            });
                            spawn_check_data_pack(snap, proxy.clone());
                        }
                    }
                    "save_config" => {
                        let snap = {
                            let mut c = cfg.lock().unwrap();
                            if let Some(x) = v.get("nickname").and_then(|s| s.as_str()) {
                                c.nickname = x.trim().to_string();
                            }
                            if let Some(x) = v.get("gta_dir").and_then(|s| s.as_str()) {
                                c.gta_dir = x.trim().to_string();
                            }
                            if let Some(x) = v.get("borderless").and_then(|b| b.as_bool()) {
                                c.borderless = x;
                            }
                            if let Some(x) = v.get("ui_manifest_url").and_then(|s| s.as_str()) {
                                c.ui_manifest_url = x.trim().to_string();
                            }
                            if let Some(x) = v.get("manifest_url").and_then(|s| s.as_str()) {
                                c.manifest_url = x.trim().to_string();
                            }
                            if let Some(x) = v.get("data_manifest_url").and_then(|s| s.as_str()) {
                                c.data_manifest_url = x.trim().to_string();
                            }
                            if let Some(x) = v.get("base_game_url").and_then(|s| s.as_str()) {
                                c.base_game_url = x.trim().to_string();
                            }
                            c.enforce_official_urls();
                            let _ = c.save();
                            c.clone()
                        };
                        if let Ok(cv) = serde_json::to_value(&snap) {
                            eval_json_call(&main_wv, "applyConfig", &cv);
                        }
                        eval_session(
                            &main_wv,
                            is_playing,
                            if is_playing { "En partida" } else { "Guardado" },
                            "Configuracion guardada correctamente.",
                        );
                        let p = proxy.clone();
                        let dir = snap.gta_dir.clone();
                        std::thread::spawn(move || {
                            let rep = scan_gta_directory(&dir);
                            let _ = p.send_event(AppEvent::AnticheatReady(rep));
                        });
                        spawn_check_data_pack(snap, proxy.clone());
                    }
                    "scan" => {
                        let dir = cfg.lock().unwrap().gta_dir.clone();
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            let rep = scan_gta_directory(&dir);
                            let _ = p.send_event(AppEvent::AnticheatReady(rep));
                        });
                    }
                    "sync" => {
                        let snap = cfg.lock().unwrap().clone();
                        spawn_sync(snap.clone(), proxy.clone());
                        spawn_check_data_pack(snap, proxy.clone());
                    }
                    "check_data_pack" => {
                        let snap = cfg.lock().unwrap().clone();
                        spawn_check_data_pack(snap, proxy.clone());
                    }
                    "download_data" => {
                        if is_playing || launching || is_data_downloading() || is_self_updating() {
                            return;
                        }
                        let pick_folder = v.get("pick_folder").and_then(|b| b.as_bool()).unwrap_or(false);
                        let force = v.get("force").and_then(|b| b.as_bool()).unwrap_or(false);
                        let dest_override = if pick_folder {
                            match rfd::FileDialog::new()
                                .set_title("Elegí la carpeta donde instalar la copia limpia")
                                .pick_folder()
                            {
                                Some(folder) => Some(folder),
                                None => return,
                            }
                        } else {
                            None
                        };
                        let snap = cfg.lock().unwrap().clone();
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            run_download_pipeline(&snap, dest_override, force, |prog| {
                                let _ = p.send_event(AppEvent::DataDownloadUpdate(prog));
                            });
                        });
                    }
                    "pause_data_download" => {
                        pause_data_download();
                    }
                    "cancel_data_download" => {
                        cancel_data_download();
                    }
                    "self_update" => {
                        if is_playing || launching || is_data_downloading() || is_self_updating() {
                            return;
                        }
                        let Some(info) = latest_launcher_update().filter(|u| u.available) else {
                            let snap = cfg.lock().unwrap().clone();
                            spawn_sync(snap, proxy.clone());
                            return;
                        };
                        spawn_self_update(info, proxy.clone());
                    }
                    "open_logs" => {
                        let dir = app_data_dir();
                        let _ = Command::new("explorer.exe").arg(dir).spawn();
                    }
                    "play" => {
                        // Bloquear doble click / segundo Jugar mientras se lanza, se descarga, actualiza o se juega
                        if is_playing || launching || is_data_downloading() || is_self_updating() {
                            return;
                        }
                        if !ui_cache_ready() {
                            eval_session(
                                &main_wv,
                                false,
                                "Preparando interfaz",
                                "Esperá a que termine de descargarse la interfaz del juego.",
                            );
                            return;
                        }
                        launching = true;
                        let snap = {
                            let mut c = cfg.lock().unwrap();
                            if let Some(x) = v.get("nickname").and_then(|s| s.as_str()) {
                                c.nickname = x.trim().to_string();
                            }
                            let _ = c.save();
                            c.clone()
                        };
                        eval_session(
                            &main_wv,
                            true,
                            "Iniciando...",
                            "Verificando integridad Anticheat e iniciando GTA San Andreas...",
                        );
                        ipc.reset_ac_flag();
                        let ipc_port = ipc.port;
                        let ipc_token = ipc.token.clone();
                        let p = proxy.clone();
                        std::thread::spawn(move || {
                            // 0. Igual que Android: buscar actualizaciones en cada Jugar, no solo al
                            //    abrir el launcher.
                            for _ in 0..6000 {
                                if !is_syncing() {
                                    break;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(100));
                            }
                            // No se juega con versiones viejas: si la actualizacion falla, no se lanza.
                            let failed = std::cell::RefCell::new(None::<String>);
                            // verify_all: compara con el servidor tambien los archivos sin hash (UI) y repara
                            sync_all(&snap, true, |prog| {
                                // "busy": la otra descarga sigue en curso, asi que todavia no esta al dia
                                if prog.stage == "busy" || (prog.done && !prog.ok) {
                                    log_line(&format!("sync: {}", prog.detail));
                                    *failed.borrow_mut() = Some(prog.detail.clone());
                                }
                                let _ = p.send_event(AppEvent::SyncUpdate(prog));
                            });
                            // Primero el launcher: con uno viejo no se entra, aunque lo demas haya fallado
                            if LAUNCHER_OUTDATED.load(Ordering::SeqCst) {
                                let _ = p.send_event(AppEvent::PlayNeedsUpdate);
                                return;
                            }
                            // Sin verificacion contra el servidor (sin internet o caido) no se juega
                            if let Some(detail) = failed.into_inner() {
                                let _ = p.send_event(AppEvent::LaunchResult(Err(format!(
                                    "{} Hace falta la última versión para jugar: revisá tu conexión y tocá Jugar de nuevo.",
                                    detail
                                ))));
                                return;
                            }
                            // Desde aca no se tocan binarios ni mods hasta que se cierre el juego
                            GAME_RUNNING.store(true, Ordering::SeqCst);

                            // La copia limpia trae un mod que fuerza la ventana: tiene que seguir la opcion
                            match data_download::apply_screen_mode(&snap) {
                                Ok(Some(on)) => log_line(if on { "mod de ventana prendido" } else { "mod de ventana apagado" }),
                                Ok(None) => {}
                                Err(e) => log_line(&format!("no se pudo cambiar el mod de ventana: {e}")),
                            }

                            // 1. Re-verificar juego limpio justo antes de lanzar
                            let rep = scan_gta_directory(&snap.gta_dir);
                            let clean = rep.clean;
                            let summary = rep.summary.clone();
                            let _ = p.send_event(AppEvent::AnticheatReady(rep));
                            if !clean {
                                let _ = p.send_event(AppEvent::LaunchResult(Err(summary)));
                                return;
                            }

                            // 2. Localizar binarios companeros (arp_bootstrap.exe + arp_client.dll)
                            let Some(bootstrap) = find_companion_file("arp_bootstrap.exe") else {
                                let _ = p.send_event(AppEvent::LaunchResult(Err(
                                    "Falta arp_bootstrap.exe o no es el oficial. Puede que el antivirus lo haya borrado: volvé a abrir el launcher.".into(),
                                )));
                                return;
                            };
                            let Some(client_dll) = find_companion_file("arp_client.dll") else {
                                let _ = p.send_event(AppEvent::LaunchResult(Err(
                                    "Falta arp_client.dll o no es el oficial. Puede que el antivirus lo haya borrado: volvé a abrir el launcher.".into(),
                                )));
                                return;
                            };

                            // 3. Ejecutar arp_bootstrap.exe (lanza gta_sa suspendido + samp.dll + arp_client.dll)
                            let out = Command::new(&bootstrap)
                                .arg(&snap.gta_dir)
                                .arg(&snap.nickname)
                                .arg(SERVER_HOST)
                                .arg(SERVER_PORT.to_string())
                                .arg(&client_dll)
                                .env("ARP_IPC_PORT", ipc_port.to_string())
                                .env("ARP_IPC_TOKEN", &ipc_token)
                                .env("ARP_BORDERLESS", if snap.borderless { "1" } else { "0" })
                                // El cliente solo carga mods si el manifest en disco es este mismo
                                .env("ARP_MANIFEST_SHA256", pc_manifest_sha().unwrap_or_default())
                                // Carpeta de mods oficiales (fuera del GTA): arp_client.dll arma su .img desde aca
                                .env(
                                    "ARP_MODS_DIR",
                                    // ARP_MODS_DIR propio = carpeta de pruebas del desarrollador (no se poda)
                                    std::env::var_os("ARP_MODS_DIR")
                                        .map(std::path::PathBuf::from)
                                        .unwrap_or_else(mods_dir),
                                )
                                .creation_flags(CREATE_NO_WINDOW) // sin ventana de consola
                                .output();

                            match out {
                                Ok(o) if o.status.success() => {
                                    let stdout = String::from_utf8_lossy(&o.stdout);
                                    let pid = stdout
                                        .lines()
                                        .find_map(|l| l.strip_prefix("PID="))
                                        .and_then(|s| s.trim().parse::<u32>().ok())
                                        .unwrap_or(0);
                                    let _ = p.send_event(AppEvent::LaunchResult(Ok(pid)));
                                }
                                Ok(o) => {
                                    let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                                    let _ = p.send_event(AppEvent::LaunchResult(Err(bootstrap_error(
                                        o.status.code(),
                                        &err,
                                    ))));
                                }
                                Err(e) => {
                                    let _ = p.send_event(AppEvent::LaunchResult(Err(format!(
                                        "No se pudo ejecutar arp_bootstrap.exe (¿lo bloqueó el antivirus?): {}",
                                        e
                                    ))));
                                }
                            }
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    });
}
