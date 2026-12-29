use crate::anticheat::{check_loaded_modules_csv, compute_handshake_token, hwid_short, scan_running_processes};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub enum IpcEvent {
    ClientReady(String),
    GtaHwnd(isize),
    UiPayload(String),
    ModalEsc,
    AcVerified(bool, String),
    ClientDisconnected,
}

/// Conexion activa: (id de sesion, stream de escritura). El id evita que el hilo lector de una
/// conexion vieja borre el writer de una reconexion nueva de arp_client.dll.
type Writer = Arc<Mutex<Option<(u64, TcpStream)>>>;

pub struct IpcServer {
    pub port: u16,
    pub token: String,
    writer: Writer,
    ac: Arc<Mutex<AcState>>,
}

/// Estado del anticheat de la partida
#[derive(Default)]
struct AcState {
    /// Ultimo desafio del server: los avisos posteriores se firman con el mismo
    nonce: Option<String>,
    /// Ultimo resultado informado (true = limpio)
    reported: Option<bool>,
    /// Modulos no permitidos del ultimo reporte de arp_client.dll
    bad_mods: Vec<String>,
    /// Reportes seguidos (uno cada 5 s) con algo detectado
    strikes: u8,
}

/// Reportes seguidos con deteccion antes de avisar en plena partida (evita falsos positivos por
/// un programa que se abrio y se cerro)
const AC_STRIKES: u8 = 2;

fn ac_command(nonce: &str, clean: bool) -> String {
    let h16 = hwid_short();
    let flags = if clean { "OK" } else { "FLAG" };
    format!("CMD /_ac {} {} {}\n", compute_handshake_token(nonce, &h16, flags), h16, flags)
}

/// Limite del comando que acepta CInput::Send de SA-MP (buffer de 128 bytes con el \0)
const MAX_CMD_BYTES: usize = 127;
const MAX_AUTH_BYTES: u64 = 256;

fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Escribe solo si `id` sigue siendo la conexion activa
fn write_to(writer: &Writer, id: u64, msg: &str) {
    if let Ok(mut w) = writer.lock() {
        if let Some((wid, s)) = w.as_mut() {
            if *wid == id {
                let _ = s.write_all(msg.as_bytes());
            }
        }
    }
}

/// Lee la linea AUTH con timeout y tope de tamano (un cliente local que no manda nada o manda
/// basura no puede trabar el accept de las conexiones siguientes).
fn read_auth(stream: &TcpStream, expected_tok: &str) -> Option<BufReader<TcpStream>> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let read_stream = stream.try_clone().ok()?;
    let mut reader = BufReader::new(read_stream);
    let mut buf = Vec::new();
    {
        let mut limited = (&mut reader).take(MAX_AUTH_BYTES);
        limited.read_until(b'\n', &mut buf).ok()?;
    }
    if !buf.ends_with(b"\n") {
        return None;
    }
    let line = String::from_utf8_lossy(&buf);
    let ok = line
        .trim()
        .strip_prefix("AUTH ")
        .map(|t| t.trim() == expected_tok)
        .unwrap_or(false);
    if !ok {
        return None;
    }
    // En Windows el clon copia el timeout: hay que sacarlo del socket que LEE, no del original.
    // Si no, con el juego sin foco (sin telemetria) la sesion se cortaba a los 2 s.
    let _ = reader.get_ref().set_read_timeout(None);
    Some(reader)
}

/// Puerto y token de la partida en curso: si el launcher se reinicia con el juego abierto los
/// reutiliza, porque arp_client.dll reintenta siempre con los que recibio al arrancar.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct IpcSession {
    pub pid: u32,
    port: u16,
    token: String,
}

fn session_path() -> std::path::PathBuf {
    crate::config::app_data_dir().join("ipc-session.json")
}

impl IpcSession {
    /// Sesion guardada, solo si ese gta_sa.exe sigue abierto
    pub fn load() -> Option<Self> {
        let raw = std::fs::read_to_string(session_path()).ok()?;
        let s = serde_json::from_str::<Self>(&raw)
            .ok()
            .filter(|s| s.port != 0 && s.token.len() == 32 && crate::anticheat::is_gta_process(s.pid));
        if s.is_none() {
            Self::clear();
        }
        s
    }

    pub fn clear() {
        let _ = std::fs::remove_file(session_path());
    }
}

/// Vuelve a abrir el puerto de la sesion anterior (puede tardar en liberarse) o uno libre
fn bind_listener(resume: Option<&IpcSession>) -> std::io::Result<TcpListener> {
    if let Some(s) = resume {
        for _ in 0..10 {
            if let Ok(l) = TcpListener::bind(("127.0.0.1", s.port)) {
                return Ok(l);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    TcpListener::bind("127.0.0.1:0")
}

impl IpcServer {
    pub fn start<F>(resume: Option<&IpcSession>, on_event: F) -> Result<Self, String>
    where
        F: Fn(IpcEvent) + Send + Sync + 'static,
    {
        let listener = bind_listener(resume).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut h = Sha256::new();
        h.update(format!("ARP-IPC-{}-{}", std::process::id(), nanos).as_bytes());
        let token: String = match resume {
            Some(s) => s.token.clone(),
            None => hex::encode(h.finalize()).chars().take(32).collect(),
        };

        let writer: Writer = Arc::new(Mutex::new(None));
        let ac = Arc::new(Mutex::new(AcState::default()));

        let expected_tok = Arc::new(token.clone());
        let writer_bg = Arc::clone(&writer);
        let ac_bg = Arc::clone(&ac);
        let cb = Arc::new(on_event);
        let next_id = Arc::new(AtomicU64::new(1));

        std::thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else { continue };
                let _ = stream.set_nodelay(true);
                let writer_conn = Arc::clone(&writer_bg);
                let ac_loop = Arc::clone(&ac_bg);
                let cb_loop = Arc::clone(&cb);
                let tok = Arc::clone(&expected_tok);
                let id = next_id.fetch_add(1, Ordering::SeqCst);

                // Un hilo por conexion: el AUTH ya no bloquea el accept
                std::thread::spawn(move || {
                    let Some(mut reader) = read_auth(&stream, &tok) else {
                        return;
                    };
                    if let Ok(mut g) = writer_conn.lock() {
                        *g = Some((id, stream));
                    }

                    let mut raw = Vec::with_capacity(4096);
                    loop {
                        raw.clear();
                        match reader.read_until(b'\n', &mut raw) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        // UTF-8 invalido (ej. texto del server en CP1252) no corta la sesion
                        let line = String::from_utf8_lossy(&raw);
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Some(ver) = trimmed.strip_prefix("READY ") {
                            cb_loop(IpcEvent::ClientReady(ver.to_string()));
                        } else if let Some(hwnd_s) = trimmed.strip_prefix("HWND ") {
                            if let Ok(val) = hwnd_s.trim().parse::<usize>() {
                                cb_loop(IpcEvent::GtaHwnd(val as isize));
                            }
                        } else if let Some(json) = trimmed.strip_prefix("UI ") {
                            // Interceptar desafio criptografico Anticheat antes de llegar al WebView
                            if json.contains("\"ui\":\"ac_chal\"") {
                                if let Ok(v) = serde_json::from_str::<serde_json::Value>(json) {
                                    if let Some(nonce) = v.get("nonce").and_then(|x| x.as_str()) {
                                        let procs = scan_running_processes();
                                        let (clean_now, bad_mods) = {
                                            let mut st = ac_loop.lock().unwrap_or_else(|e| e.into_inner());
                                            let clean = st.bad_mods.is_empty() && procs.is_empty();
                                            st.nonce = Some(nonce.to_string());
                                            st.reported = Some(clean);
                                            (clean, st.bad_mods.clone())
                                        };
                                        write_to(&writer_conn, id, &ac_command(nonce, clean_now));
                                        cb_loop(IpcEvent::AcVerified(
                                            clean_now,
                                            if clean_now {
                                                format!("Handshake Anticheat OK (HWID {})", hwid_short())
                                            } else {
                                                format!("Alerta Anticheat: módulos {:?}, programas {:?}", bad_mods, procs)
                                            },
                                        ));
                                    }
                                }
                                continue;
                            }
                            cb_loop(IpcEvent::UiPayload(json.to_string()));
                        } else if trimmed == "MODAL_ESC" {
                            cb_loop(IpcEvent::ModalEsc);
                        } else if let Some(mods_csv) = trimmed.strip_prefix("MODS ") {
                            let bad_mods = check_loaded_modules_csv(mods_csv);
                            let bad_procs = scan_running_processes();
                            let clean = bad_mods.is_empty() && bad_procs.is_empty();
                            // Solo se avisa cuando el resultado cambia, y una deteccion recien
                            // con AC_STRIKES reportes seguidos
                            let (changed, nonce) = {
                                let mut st = ac_loop.lock().unwrap_or_else(|e| e.into_inner());
                                st.bad_mods = bad_mods.clone();
                                st.strikes = if clean { 0 } else { st.strikes.saturating_add(1) };
                                let confirmed = clean || st.strikes >= AC_STRIKES;
                                let changed = confirmed && st.reported.unwrap_or(true) != clean;
                                if changed {
                                    st.reported = Some(clean);
                                }
                                (changed, st.nonce.clone())
                            };
                            if changed {
                                if let Some(n) = nonce {
                                    write_to(&writer_conn, id, &ac_command(&n, clean));
                                }
                                cb_loop(IpcEvent::AcVerified(
                                    clean,
                                    if clean {
                                        "Anticheat: ya no se detectan programas ni módulos no permitidos.".into()
                                    } else {
                                        format!(
                                            "Integridad comprometida: módulos {:?}, programas {:?}",
                                            bad_mods, bad_procs
                                        )
                                    },
                                ));
                            }
                        }
                    }
                    let mut was_current = false;
                    if let Ok(mut g) = writer_conn.lock() {
                        if matches!(g.as_ref(), Some((wid, _)) if *wid == id) {
                            *g = None;
                            was_current = true;
                        }
                    }
                    if was_current {
                        cb_loop(IpcEvent::ClientDisconnected);
                    }
                });
            }
        });

        Ok(Self {
            port,
            token,
            writer,
            ac,
        })
    }

    /// Guarda puerto y token para poder retomar la partida `pid` si se reinicia el launcher
    pub fn save_session(&self, pid: u32) {
        let s = IpcSession { pid, port: self.port, token: self.token.clone() };
        if let Ok(json) = serde_json::to_string(&s) {
            let _ = std::fs::write(session_path(), json);
        }
    }

    /// Envia una linea de protocolo. Rechaza saltos de linea y caracteres de control para que
    /// nadie (ej. el WebView) pueda inyectar lineas CURSOR/FOCUS/CMD extra.
    pub fn send_line(&self, line: &str) {
        if line.chars().any(|c| c.is_control()) {
            return;
        }
        if let Ok(mut g) = self.writer.lock() {
            if let Some((_, s)) = g.as_mut() {
                let msg = format!("{}\n", line);
                if s.write_all(msg.as_bytes()).is_err() {
                    *g = None;
                }
            }
        }
    }

    pub fn send_cmd(&self, cmd: &str) {
        // Los SMS del celular pueden traer saltos de linea: pasan a espacio. El resto de los
        // caracteres de control se descarta. Corte a 127 bytes (limite de CInput::Send).
        let cleaned: String = cmd
            .chars()
            .filter_map(|c| match c {
                '\r' | '\n' | '\t' => Some(' '),
                c if c.is_control() => None,
                c => Some(c),
            })
            .collect();
        let clean = truncate_utf8(cleaned.trim(), MAX_CMD_BYTES).trim_end();
        if !clean.is_empty() {
            self.send_line(&format!("CMD {}", clean));
        }
    }

    pub fn set_cursor(&self, mode: i32) {
        self.send_line(&format!("CURSOR {}", mode));
    }

    pub fn focus_game(&self) {
        self.send_line("FOCUS");
    }

    pub fn reset_ac_flag(&self) {
        *self.ac.lock().unwrap_or_else(|e| e.into_inner()) = AcState::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avisa_detecciones_y_recuperacion() {
        let srv = IpcServer::start(None, |_| {}).unwrap();
        let mut c = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut r = BufReader::new(c.try_clone().unwrap());
        let mut next = |c: &mut TcpStream, msg: &str| {
            c.write_all(msg.as_bytes()).unwrap();
            let mut l = String::new();
            r.read_line(&mut l).unwrap();
            l
        };
        let auth = format!("AUTH {}\nUI {{\"ui\":\"ac_chal\",\"nonce\":\"a-b\"}}\n", srv.token);
        assert_eq!(next(&mut c, &auth), ac_command("a-b", true));
        // Un solo reporte no alcanza: el segundo seguido avisa, y al limpiarse se vuelve a OK
        c.write_all(b"MODS samp.dll,cleo.asi\nMODS samp.dll\n").unwrap();
        assert_eq!(next(&mut c, "MODS cleo.asi\nMODS cleo.asi\n"), ac_command("a-b", false));
        assert_eq!(next(&mut c, "MODS samp.dll\n"), ac_command("a-b", true));
    }

    #[test]
    fn retoma_el_mismo_puerto() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let _c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        drop(l.accept().unwrap());
        drop(l);
        let s = IpcSession { pid: 1, port, token: "x".repeat(32) };
        assert_eq!(bind_listener(Some(&s)).unwrap().local_addr().unwrap().port(), port);
    }
}
