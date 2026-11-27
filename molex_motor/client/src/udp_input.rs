use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;

use crate::models::MolexError;

#[cfg_attr(feature = "uniffi-bindings", derive(uniffi::Object))]
pub struct MolexInputClient {
    host: String,
    port: u16,
    target: String,
    resolved_addr: Option<SocketAddr>,
    socket: UdpSocket,
}

impl MolexInputClient {
    pub fn new_with_port(host: String, port: u16) -> Result<Arc<Self>, MolexError> {
        let clean_host = host.trim().to_string();
        let effective_port = if port == 0 { 9090 } else { port };
        let target = format!("{}:{}", clean_host, effective_port);
        let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| MolexError::Generic(e.to_string()))?;
        let _ = socket.set_nonblocking(true);

        let resolved_addr = target
            .to_socket_addrs()
            .ok()
            .and_then(|mut iter| iter.next());

        Ok(Arc::new(Self {
            host: clean_host,
            port: effective_port,
            target,
            resolved_addr,
            socket,
        }))
    }

    #[inline]
    fn send_raw(&self, payload: &[u8]) {
        if let Some(addr) = self.resolved_addr {
            let _ = self.socket.send_to(payload, addr);
        } else {
            let _ = self.socket.send_to(payload, &self.target);
        }
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn send_move(&self, x_percent: f32, y_percent: f32) {
        let x = x_percent.clamp(0.0, 1.0);
        let y = y_percent.clamp(0.0, 1.0);
        let msg = format!("M:{:.5},{:.5}", x, y);
        self.send_raw(msg.as_bytes());
    }

    pub fn send_click(&self, x_percent: f32, y_percent: f32, button: &str) {
        let x = x_percent.clamp(0.0, 1.0);
        let y = y_percent.clamp(0.0, 1.0);
        let msg = format!("C:{:.5},{:.5},{}", x, y, button);
        self.send_raw(msg.as_bytes());
    }

    pub fn send_mouse_button(&self, x_percent: f32, y_percent: f32, button: &str, pressed: bool) {
        let x = x_percent.clamp(0.0, 1.0);
        let y = y_percent.clamp(0.0, 1.0);
        let state = if pressed { 1 } else { 0 };
        let msg = format!("C:{:.5},{:.5},{},{}", x, y, button, state);
        self.send_raw(msg.as_bytes());
    }

    pub fn send_wheel(&self, dx: i32, dy: i32) {
        let msg = format!("W:{},{}", dx, dy);
        self.send_raw(msg.as_bytes());
    }

    pub fn send_key(&self, linux_keycode: u16, state: i32) {
        let msg = format!("K:{}:{}", linux_keycode, state);
        self.send_raw(msg.as_bytes());
    }

    pub fn send_key_combo(&self, keycodes: &[u16]) {
        for &code in keycodes {
            self.send_key(code, 1);
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        for &code in keycodes.iter().rev() {
            self.send_key(code, 0);
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    }

    pub fn send_set_monitor(&self, monitor: &str) {
        let clean = monitor.trim();
        if !clean.is_empty() {
            let msg = format!("SET_MONITOR:{}", clean);
            self.send_raw(msg.as_bytes());
        }
    }

    pub fn send_set_quality(&self, quality: &str) {
        let clean = quality.trim().to_ascii_lowercase();
        if matches!(clean.as_str(), "low" | "balanced" | "high") {
            let msg = format!("SET_QUALITY:{}", clean);
            self.send_raw(msg.as_bytes());
        }
    }

    /// Envía ráfaga redundante `RELEASE_ALL` (3x UDP) para asegurar que ningún modificador
    /// (`Super`, `Shift`, `Ctrl`, `Alt`) o botón de ratón quede pegado en Niri/Hyprland.
    pub fn send_release_all(&self) {
        for i in 0..3 {
            self.send_raw(b"RELEASE_ALL");
            if i < 2 {
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
        }
    }

    /// Reenvía directamente un datagrama compacto (`M:`, `C:`, `W:`, `K:`, `RELEASE_ALL`, `SET_MONITOR:`, `SET_QUALITY:`)
    /// sin allocaciones ni locks adicionales (usado por el puente WebSocket local de baja latencia).
    pub fn send_datagram_text(&self, text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.len() > 256 {
            return false;
        }
        let valid = trimmed == "RELEASE_ALL"
            || trimmed == "RESET_INPUT"
            || trimmed.starts_with("M:")
            || trimmed.starts_with("C:")
            || trimmed.starts_with("W:")
            || trimmed.starts_with("K:")
            || trimmed.starts_with("SET_MONITOR:")
            || trimmed.starts_with("SET_QUALITY:");
        if !valid {
            return false;
        }
        self.send_raw(trimmed.as_bytes());
        true
    }
}

#[cfg_attr(feature = "uniffi-bindings", uniffi::export)]
impl MolexInputClient {
    #[cfg_attr(feature = "uniffi-bindings", uniffi::constructor)]
    pub fn new(host: String) -> Result<Arc<Self>, MolexError> {
        Self::new_with_port(host, 9090)
    }

    pub fn send_mouse_move(&self, x_percent: f32, y_percent: f32) {
        self.send_move(x_percent, y_percent);
    }

    pub fn send_mouse_click(&self, x_percent: f32, y_percent: f32, is_right_click: bool) {
        let btn = if is_right_click { "RIGHT" } else { "LEFT" };
        self.send_click(x_percent, y_percent, btn);
    }

    pub fn send_key_event(&self, linux_keycode: u16, state: i32) {
        self.send_key(linux_keycode, state);
    }

    pub fn send_monitor_switch(&self, monitor: String) {
        self.send_set_monitor(&monitor);
    }
}
