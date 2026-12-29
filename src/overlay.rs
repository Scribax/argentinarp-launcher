use crate::config::{find_local_shared_ui_dir, ui_cache_dir};
use base64::Engine;
use std::borrow::Cow;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tao::dpi::{PhysicalPosition, PhysicalSize};
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::platform::windows::WindowExtWindows;
use tao::window::{Window, WindowBuilder};
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, MapVirtualKeyW, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, VK_LMENU, VK_MENU,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId, IsIconic, IsWindow, SetForegroundWindow, SetWindowLongW,
    SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SW_HIDE, SW_SHOWNA, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use wry::http::{header::CONTENT_TYPE, Response, StatusCode};
use wry::{WebView, WebViewBuilder};

const SHARED_BRIDGE_SHIM: &str = r#"
(function() {
  if (!window.ARPAndroidBridge) {
    window.ARPAndroidBridge = {
      platform: function() { return 'pc'; },
      send: function(cmd) {
        try { window.ipc.postMessage(JSON.stringify({ type: 'cmd', cmd: String(cmd || '') })); } catch (e) {}
      },
      close: function() {
        try { window.ipc.postMessage(JSON.stringify({ type: 'close' })); } catch (e) {}
      }
    };
  }
  window.chrome = window.chrome || {};
  window.chrome.webview = window.chrome.webview || {
    postMessage: function(msg) {
      try {
        window.ipc.postMessage(typeof msg === 'string' ? msg : JSON.stringify(msg));
      } catch (e) {}
    }
  };
})();
"#;

#[derive(Debug, Clone)]
pub enum OverlayAction {
    SendCmd(String),
    CloseModal,
}

fn mime_for_path(path: &str) -> &'static str {
    let lower = path.to_lowercase();
    if lower.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else if lower.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if lower.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".woff2") {
        "font/woff2"
    } else {
        "application/octet-stream"
    }
}

fn resolve_ui_file(rel: &str) -> Option<PathBuf> {
    let clean = rel.trim_start_matches('/').replace('\\', "/");
    if clean.is_empty() || clean.contains("..") || clean.contains(':') {
        return None;
    }
    let p_cache = ui_cache_dir().join(&clean);
    if p_cache.is_file() {
        return Some(p_cache);
    }
    if let Some(local) = find_local_shared_ui_dir() {
        let p_local = local.join(&clean);
        if p_local.is_file() {
            return Some(p_local);
        }
    }
    None
}

fn serve_arp_protocol(uri_path: &str) -> Response<Cow<'static, [u8]>> {
    let path = uri_path.split('?').next().unwrap_or(uri_path);
    if let Some(file_path) = resolve_ui_file(path) {
        if let Ok(bytes) = std::fs::read(&file_path) {
            return Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, mime_for_path(path))
                .header("Cache-Control", "no-store")
                .body(Cow::Owned(bytes))
                .unwrap();
        }
    }
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Cow::Borrowed(b"Not Found" as &[u8]))
        .unwrap()
}

unsafe fn apply_ex_style(hwnd: isize, click_through: bool, no_activate: bool) {
    let h = hwnd as HWND;
    let mut ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
    // WS_EX_LAYERED en ambos overlays evita el fondo blanco GDI y garantiza alfa 100% nitido
    ex |= WS_EX_TOOLWINDOW | WS_EX_LAYERED;
    if no_activate {
        ex |= WS_EX_NOACTIVATE;
    }
    if click_through {
        ex |= WS_EX_TRANSPARENT;
    }
    SetWindowLongW(h, GWL_EXSTYLE, ex as i32);
}

unsafe fn set_win_bounds_exact(hwnd: isize, x: i32, y: i32, w: i32, h: i32) {
    SetWindowPos(
        hwnd as HWND,
        HWND_TOPMOST,
        x,
        y,
        w,
        h,
        SWP_NOACTIVATE,
    );
}

unsafe fn set_win_visible_noactivate(hwnd: isize, visible: bool) {
    let h = hwnd as HWND;
    if visible {
        ShowWindow(h, SW_SHOWNA);
        SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    } else {
        ShowWindow(h, SW_HIDE);
    }
}

/// Trae la ventana al frente. Si Windows lo niega (el juego tiene el foco), una pulsacion de Alt
/// da el permiso: es lo mismo que hace tao en set_focus.
unsafe fn focus_window(hwnd: isize) {
    let h = hwnd as HWND;
    if GetForegroundWindow() == h || SetForegroundWindow(h) != 0 {
        return;
    }
    let scan = MapVirtualKeyW(VK_MENU as u32, 0) as u8;
    keybd_event(VK_LMENU as u8, scan, KEYEVENTF_EXTENDEDKEY, 0);
    keybd_event(VK_LMENU as u8, scan, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP, 0);
    SetForegroundWindow(h);
}

fn parse_ipc_message(raw: &str) -> Option<OverlayAction> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let kind = v.get("type")?.as_str()?;
    if kind == "cmd" {
        let cmd = v.get("cmd")?.as_str()?.trim().to_string();
        if !cmd.is_empty() {
            return Some(OverlayAction::SendCmd(cmd));
        }
    } else if kind == "close" {
        return Some(OverlayAction::CloseModal);
    }
    None
}

// Titulo de la ventana modal: arp_client.dll deja hablar con el celular enfocado solo con el
// segundo (nadie esta escribiendo en un campo de texto)
const MODAL_TITLE: &str = "ARP UI Modal";
const MODAL_TITLE_VOICE: &str = "ARP UI Modal voz";
const TYPING_WATCH_JS: &str = r#"(() => { let last = null; setInterval(() => {
  const e = document.activeElement;
  const t = !!e && (e.isContentEditable || e.tagName === 'TEXTAREA' || (e.tagName === 'INPUT' && !['button','checkbox','radio','range','submit'].includes(e.type)));
  if (t !== last && window.ipc) { last = t; window.ipc.postMessage(JSON.stringify({ type: 'typing', on: t })); }
}, 100); })();"#;

fn set_typing_title(hwnd: isize, typing: bool) {
    let title: Vec<u16> = (if typing { MODAL_TITLE } else { MODAL_TITLE_VOICE }).encode_utf16().chain([0]).collect();
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW(hwnd as _, title.as_ptr());
    }
}

/// Gestor de Overlays WebView2 para PC-Full:
///   1. hud_win (click-through, lazy): solo crea WebView2 si el HUD nativo DX9 falla y hace fallback a HTML
///   2. modal_win (interactivo, transparente 100%): Celular, Casino, Trabajos, Novedades
pub struct OverlayManager {
    gta_hwnd: isize,
    hud_win: Window,
    hud_wv: Option<WebView>,
    modal_win: Window,
    modal_wv: WebView,
    hud_has_data: bool,
    modal_active: bool,
    last_rect: (i32, i32, i32, i32),
    last_visible: bool,
    /// (HUD visible, modal activo, ventana en primer plano) ya aplicado a las ventanas
    applied: Option<(bool, bool, isize)>,
    focus_grace_until: Option<Instant>,
    focus_retry_done: bool,
}

impl OverlayManager {
    pub fn create<E: 'static>(
        target: &EventLoopWindowTarget<E>,
        proxy: EventLoopProxy<E>,
        map_action: fn(OverlayAction) -> E,
    ) -> Result<Self, String> {
        let make_win = |title: &str| -> Result<Window, String> {
            WindowBuilder::new()
                .with_title(title)
                .with_inner_size(PhysicalSize::new(1280, 720))
                .with_position(PhysicalPosition::new(0, 0))
                .with_decorations(false)
                .with_transparent(true)
                .with_resizable(true) // Permite redimensionar exacto al rect de GTA SA sin clamping!
                .with_always_on_top(true)
                .with_visible(false)
                .build(target)
                .map_err(|e| e.to_string())
        };

        let hud_win = make_win("ARP HUD Overlay")?;
        let modal_win = make_win(MODAL_TITLE)?;
        let modal_hwnd = modal_win.hwnd() as isize;

        unsafe {
            apply_ex_style(hud_win.hwnd(), true, true);
            apply_ex_style(modal_win.hwnd(), false, false);
        }

        let modal_wv = WebViewBuilder::new()
            .with_transparent(true)
            .with_background_color((0, 0, 0, 0))
            .with_initialization_script(SHARED_BRIDGE_SHIM)
            .with_custom_protocol("arp".into(), |_id, req| serve_arp_protocol(req.uri().path()))
            .with_initialization_script(TYPING_WATCH_JS)
            .with_ipc_handler(move |req| {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(req.body()) {
                    if v.get("type").and_then(|t| t.as_str()) == Some("typing") {
                        set_typing_title(modal_hwnd, v.get("on").and_then(|o| o.as_bool()).unwrap_or(true));
                        return;
                    }
                }
                if let Some(act) = parse_ipc_message(req.body()) {
                    let _ = proxy.send_event(map_action(act));
                }
            })
            .with_url("http://arp.localhost/index.html")
            .build(&modal_win)
            .map_err(|e| format!("modal webview: {}", e))?;

        Ok(Self {
            gta_hwnd: 0,
            hud_win,
            hud_wv: None,
            modal_win,
            modal_wv,
            hud_has_data: false,
            modal_active: false,
            last_rect: (0, 0, 0, 0),
            last_visible: false,
            applied: None,
            focus_grace_until: None,
            focus_retry_done: false,
        })
    }

    fn ensure_hud_wv(&mut self) -> Option<&WebView> {
        if self.hud_wv.is_none() {
            if let Ok(wv) = WebViewBuilder::new()
                .with_transparent(true)
                .with_background_color((0, 0, 0, 0))
                .with_initialization_script(SHARED_BRIDGE_SHIM)
                .with_custom_protocol("arp".into(), |_id, req| serve_arp_protocol(req.uri().path()))
                .with_url("http://arp.localhost/hud_overlay.html")
                .build(&self.hud_win)
            {
                let (_, _, w, h) = self.last_rect;
                if w > 0 && h > 0 {
                    let _ = wv.set_bounds(wry::Rect {
                        position: PhysicalPosition::new(0, 0).into(),
                        size: PhysicalSize::new(w as u32, h as u32).into(),
                    });
                }
                self.hud_wv = Some(wv);
            }
        }
        self.hud_wv.as_ref()
    }

    pub fn is_modal_active(&self) -> bool {
        self.modal_active
    }

    pub fn attach_gta_hwnd(&mut self, hwnd: isize) {
        self.gta_hwnd = hwnd;
        self.last_rect = (0, 0, 0, 0);
        self.applied = None;
        self.sync_geometry_and_visibility();
    }

    pub fn reload_ui(&self) {
        if let Some(wv) = &self.hud_wv {
            let _ = wv.load_url("http://arp.localhost/hud_overlay.html");
        }
        let _ = self.modal_wv.load_url("http://arp.localhost/index.html");
    }

    pub fn detach_and_hide(&mut self) {
        self.gta_hwnd = 0;
        self.hud_has_data = false;
        self.modal_active = false;
        self.last_visible = false;
        self.hide_all_windows();
    }

    fn hide_all_windows(&mut self) {
        self.applied = None;
        unsafe {
            set_win_visible_noactivate(self.hud_win.hwnd(), false);
        }
        self.hide_modal_win();
    }

    pub fn handle_ui_json(&mut self, json: &str) {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(json) else {
            return;
        };
        let Some(ui) = val.get("ui").and_then(|v| v.as_str()) else {
            return;
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(json.as_bytes());

        match ui {
            "hud" | "needs" | "speedo" => {
                // Solo fallback HTML (si el HUD nativo DX9 fallo): crea hud_wv bajo demanda
                self.hud_has_data = true;
                let js = format!("window.ARPHud && window.ARPHud.receiveBase64('{}');", b64);
                if let Some(wv) = self.ensure_hud_wv() {
                    let _ = wv.evaluate_script(&js);
                }
                self.sync_geometry_and_visibility();
            }
            "close" => {
                self.close_modal_visual();
            }
            _ => {
                // Modal interactivo: inventory, phone, jobs, market, quickmenu, casino
                self.modal_active = true;
                let js = format!("window.ARPUI && window.ARPUI.receiveBase64('{}');", b64);
                let _ = self.modal_wv.evaluate_script(&js);
                self.sync_geometry_and_visibility();
                self.show_modal_win();
                unsafe { focus_window(self.modal_win.hwnd()) };
            }
        }
    }

    /// Nunca usar set_visible/set_focus de tao con esta ventana: reescriben los estilos y borran
    /// WS_EX_LAYERED. Reponerlo despues de mostrarla llega tarde y a veces el fondo queda blanco.
    fn show_modal_win(&self) {
        unsafe {
            let hwnd = self.modal_win.hwnd();
            if GetWindowLongW(hwnd as HWND, GWL_EXSTYLE) as u32 & WS_EX_LAYERED == 0 {
                apply_ex_style(hwnd, false, false);
            }
            set_win_visible_noactivate(hwnd, true);
        }
    }

    fn hide_modal_win(&self) {
        unsafe { set_win_visible_noactivate(self.modal_win.hwnd(), false) };
    }

    pub fn close_modal_visual(&mut self) {
        if self.modal_active {
            self.modal_active = false;
            let _ = self.modal_wv.evaluate_script("window.ARPUI && window.ARPUI.onHidden();");
            // Devolver el foco a GTA ANTES de ocultar el modal: mientras el modal es la ventana
            // activa, nuestro proceso tiene permiso de SetForegroundWindow. Si se oculta primero,
            // Windows activa otra ventana (launcher/escritorio), el HUD se esconde y queda roto.
            unsafe {
                if self.gta_hwnd != 0 && IsWindow(self.gta_hwnd as HWND) != 0 {
                    SetForegroundWindow(self.gta_hwnd as HWND);
                }
            }
            self.hide_modal_win();
            self.focus_grace_until = Some(Instant::now() + Duration::from_millis(1500));
            self.focus_retry_done = false;
            self.last_rect = (0, 0, 0, 0);
            self.sync_geometry_and_visibility();
        }
    }

    pub fn sync_geometry_and_visibility(&mut self) {
        if self.gta_hwnd == 0 {
            if self.last_visible {
                self.hide_all_windows();
                self.last_visible = false;
            }
            return;
        }

        unsafe {
            let gta = self.gta_hwnd as HWND;
            if IsWindow(gta) == 0 {
                self.detach_and_hide();
                return;
            }

            if IsIconic(gta) != 0 {
                if self.last_visible {
                    self.hide_all_windows();
                    self.last_visible = false;
                }
                return;
            }

            let fg = GetForegroundWindow();
            let hud_h = self.hud_win.hwnd() as HWND;
            let mod_h = self.modal_win.hwnd() as HWND;
            let mut is_game_focused = fg == gta || fg == hud_h || fg == mod_h;
            if !is_game_focused {
                // Justo despues de cerrar un menu, el foco puede tardar en volver a GTA:
                // no esconder el HUD durante la ventana de gracia, salvo que el usuario haya
                // pasado a OTRO programa (alt-tab): ahi no se le roba el foco.
                if let Some(until) = self.focus_grace_until {
                    let mut fg_pid: u32 = 0;
                    if !fg.is_null() {
                        GetWindowThreadProcessId(fg, &mut fg_pid);
                    }
                    let mut gta_pid: u32 = 0;
                    GetWindowThreadProcessId(gta, &mut gta_pid);
                    let fg_is_ours = fg.is_null()
                        || fg_pid == std::process::id()
                        || (gta_pid != 0 && fg_pid == gta_pid);
                    if Instant::now() < until && fg_is_ours {
                        if !self.focus_retry_done {
                            self.focus_retry_done = true;
                            SetForegroundWindow(gta);
                        }
                        is_game_focused = true;
                    } else {
                        self.focus_grace_until = None;
                    }
                }
            } else if fg == gta {
                self.focus_grace_until = None;
            }

            if !is_game_focused {
                if self.last_visible {
                    self.hide_all_windows();
                    self.last_visible = false;
                }
                return;
            }

            let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            if GetClientRect(gta, &mut rc) == 0 {
                return;
            }
            let mut tl = POINT { x: rc.left, y: rc.top };
            ClientToScreen(gta, &mut tl);
            let w = (rc.right - rc.left).max(320);
            let h = (rc.bottom - rc.top).max(240);
            let rect = (tl.x, tl.y, w, h);

            if rect != self.last_rect {
                self.last_rect = rect;
                self.applied = None;
                set_win_bounds_exact(self.hud_win.hwnd(), tl.x, tl.y, w, h);
                set_win_bounds_exact(self.modal_win.hwnd(), tl.x, tl.y, w, h);
                if let Some(wv) = &self.hud_wv {
                    let _ = wv.set_bounds(wry::Rect {
                        position: PhysicalPosition::new(0, 0).into(),
                        size: PhysicalSize::new(w as u32, h as u32).into(),
                    });
                }
                let _ = self.modal_wv.set_bounds(wry::Rect {
                    position: PhysicalPosition::new(0, 0).into(),
                    size: PhysicalSize::new(w as u32, h as u32).into(),
                });
            }

            let show_hud = self.hud_has_data && !self.modal_active;
            // Se corre cada 50 ms: tocar las ventanas solo si algo cambio. El cambio de foco cuenta
            // porque el juego puede haber quedado por encima del HUD al activarse.
            let state = (show_hud, self.modal_active, fg as isize);
            if self.applied != Some(state) {
                self.applied = Some(state);
                set_win_visible_noactivate(self.hud_win.hwnd(), show_hud);
                if self.modal_active {
                    self.show_modal_win();
                } else {
                    self.hide_modal_win();
                }
            }
            self.last_visible = show_hud || self.modal_active;
        }
    }
}
