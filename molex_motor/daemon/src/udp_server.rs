use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::{watch, RwLock};

use crate::monitor::StreamQuality;
use crate::virtual_device::{self, MolexMouse, MouseButton};

const MAX_COALESCE_BATCH: usize = 64;
/// Si una tecla o modificador queda presionado sin actividad (p. ej. pérdida UDP o cliente cerrado con Super+Shift+Q),
/// se libera automáticamente para evitar que Niri/Hyprland queden bloqueados.
const STUCK_INPUT_SAFETY_TIMEOUT: Duration = Duration::from_millis(2500);

#[derive(Debug, PartialEq)]
pub enum InputCommand {
    Move { x: f32, y: f32 },
    Click {
        x: Option<f32>,
        y: Option<f32>,
        button: MouseButton,
        state: Option<bool>,
    },
    Wheel { dx: i32, dy: i32 },
    Key { key_code: u16, state: i32 },
    SetMonitor(String),
    SetQuality(StreamQuality),
    ReleaseAll,
}

pub fn parse_input_datagram(raw: &str) -> Option<InputCommand> {
    let msg = raw.trim();
    if msg.is_empty() {
        return None;
    }

    if msg == "RELEASE_ALL" || msg == "RESET_INPUT" {
        return Some(InputCommand::ReleaseAll);
    }

    if let Some(payload) = msg.strip_prefix("K:") {
        let mut parts = payload.split(':');
        let code = parts.next()?.trim().parse::<u16>().ok()?;
        let state = parts.next()?.trim().parse::<i32>().ok()?;
        return Some(InputCommand::Key {
            key_code: code,
            state,
        });
    }

    if let Some(payload) = msg.strip_prefix("M:").or_else(|| msg.strip_prefix("MOVE:")) {
        let coords: Vec<&str> = payload.split(|c| c == ',' || c == ':').collect();
        if coords.len() >= 2 {
            let x = coords[0].trim().parse::<f32>().ok()?;
            let y = coords[1].trim().parse::<f32>().ok()?;
            return Some(InputCommand::Move { x, y });
        }
        return None;
    }

    if let Some(payload) = msg.strip_prefix("C:").or_else(|| msg.strip_prefix("CLICK:")) {
        let parts: Vec<&str> = payload.split(|c| c == ',' || c == ':').collect();
        if parts.len() >= 3 {
            let x = parts[0].trim().parse::<f32>().ok();
            let y = parts[1].trim().parse::<f32>().ok();
            let button = MouseButton::parse(parts[2]);
            let state = parts.get(3).and_then(|s| match s.trim() {
                "1" | "down" | "true" => Some(true),
                "0" | "up" | "false" => Some(false),
                _ => None,
            });
            return Some(InputCommand::Click {
                x,
                y,
                button,
                state,
            });
        } else if parts.len() == 1 {
            let button = MouseButton::parse(parts[0]);
            return Some(InputCommand::Click {
                x: None,
                y: None,
                button,
                state: None,
            });
        }
        return None;
    }

    if let Some(payload) = msg.strip_prefix("W:").or_else(|| msg.strip_prefix("SCROLL:")) {
        let coords: Vec<&str> = payload.split(|c| c == ',' || c == ':').collect();
        if coords.len() >= 2 {
            let dx = coords[0].trim().parse::<i32>().unwrap_or(0);
            let dy = coords[1].trim().parse::<i32>().unwrap_or(0);
            return Some(InputCommand::Wheel { dx, dy });
        }
        return None;
    }

    if let Some(monitor) = msg.strip_prefix("SET_MONITOR:") {
        let clean = monitor.trim();
        if !clean.is_empty() {
            return Some(InputCommand::SetMonitor(clean.to_string()));
        }
    }

    if let Some(quality) = msg.strip_prefix("SET_QUALITY:") {
        if let Some(parsed) = StreamQuality::parse(quality) {
            return Some(InputCommand::SetQuality(parsed));
        }
    }

    None
}

/// Colapsa ráfagas consecutivas de `Move` dejando únicamente la posición más reciente,
/// sin descartar nunca clics (`C:`), scroll (`W:`), teclas (`K:`), `RELEASE_ALL` ni comandos de control.
pub fn coalesce_input_batch(cmds: Vec<InputCommand>) -> Vec<InputCommand> {
    let mut out = Vec::with_capacity(cmds.len());
    let mut pending_move: Option<(f32, f32)> = None;

    for cmd in cmds {
        match cmd {
            InputCommand::Move { x, y } => {
                pending_move = Some((x, y));
            }
            other => {
                if let Some((mx, my)) = pending_move.take() {
                    let redundant_before_explicit_click = matches!(
                        other,
                        InputCommand::Click {
                            x: Some(_),
                            y: Some(_),
                            ..
                        }
                    );
                    if !redundant_before_explicit_click {
                        out.push(InputCommand::Move { x: mx, y: my });
                    }
                }
                out.push(other);
            }
        }
    }

    if let Some((mx, my)) = pending_move {
        out.push(InputCommand::Move { x: mx, y: my });
    }

    out
}

fn dispatch_command(
    dev: &mut MolexMouse,
    cmd: InputCommand,
    active_output: &Arc<RwLock<String>>,
    active_quality: &Arc<RwLock<StreamQuality>>,
    reconfig_tx: &watch::Sender<u64>,
) {
    match cmd {
        InputCommand::Move { x, y } => {
            let _ = dev.move_mouse(x, y);
        }
        InputCommand::Click {
            x,
            y,
            button,
            state,
        } => {
            if let (Some(px), Some(py)) = (x, y) {
                let _ = dev.move_mouse(px, py);
            }
            match state {
                Some(pressed) => {
                    let _ = dev.mouse_button(button, pressed);
                }
                None => {
                    let _ = dev.click(button);
                }
            }
        }
        InputCommand::Wheel { dx, dy } => {
            let _ = dev.scroll(dx, dy);
        }
        InputCommand::Key { key_code, state } => {
            let _ = dev.send_key(key_code, state);
        }
        InputCommand::ReleaseAll => {
            println!("🧹 Liberando todas las teclas y modificadores virtuales (RELEASE_ALL)");
            let _ = dev.release_all();
        }
        InputCommand::SetMonitor(monitor) => {
            let output_ref = active_output.clone();
            let tx = reconfig_tx.clone();
            tokio::spawn(async move {
                let mut guard = output_ref.write().await;
                if *guard != monitor {
                    println!("🖥️  Cambiando monitor activo a: {}", monitor);
                    *guard = monitor;
                    let next = tx.borrow().wrapping_add(1);
                    let _ = tx.send(next);
                }
            });
        }
        InputCommand::SetQuality(quality) => {
            let quality_ref = active_quality.clone();
            let tx = reconfig_tx.clone();
            tokio::spawn(async move {
                let mut guard = quality_ref.write().await;
                if *guard != quality {
                    println!(
                        "🎛️  Cambiando perfil de streaming a: {} ({} FPS, {} kbps)",
                        quality.as_str(),
                        quality.preset().fps,
                        quality.preset().bitrate_bps / 1000
                    );
                    *guard = quality;
                    let next = tx.borrow().wrapping_add(1);
                    let _ = tx.send(next);
                }
            });
        }
    }
}

pub async fn start_server(
    addr: &str,
    active_output: Arc<RwLock<String>>,
    active_quality: Arc<RwLock<StreamQuality>>,
    reconfig_tx: watch::Sender<u64>,
    mut release_all_rx: watch::Receiver<u64>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    let socket = UdpSocket::bind(addr).await?;
    println!("📡 Molex UDP Input Server escuchando en {}", addr);

    let mut device = virtual_device::create_input_device()?;
    let mut buf = [0u8; 1024];
    let _ = release_all_rx.borrow_and_update();

    loop {
        let safety_sleep = async {
            if device.has_pressed_inputs() {
                tokio::time::sleep(STUCK_INPUT_SAFETY_TIMEOUT).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            recv_res = socket.recv_from(&mut buf) => {
                let (len, _peer) = recv_res?;
                let mut batch = Vec::with_capacity(8);

                let first_msg = String::from_utf8_lossy(&buf[..len]);
                if let Some(cmd) = parse_input_datagram(&first_msg) {
                    batch.push(cmd);
                }

                for _ in 1..MAX_COALESCE_BATCH {
                    match socket.try_recv_from(&mut buf) {
                        Ok((n, _)) => {
                            let msg = String::from_utf8_lossy(&buf[..n]);
                            if let Some(cmd) = parse_input_datagram(&msg) {
                                batch.push(cmd);
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }

                for cmd in coalesce_input_batch(batch) {
                    dispatch_command(
                        &mut device,
                        cmd,
                        &active_output,
                        &active_quality,
                        &reconfig_tx,
                    );
                }
            }
            Ok(_) = release_all_rx.changed() => {
                println!("🧹 Cliente desconectado: liberando modificadores y botones virtuales");
                let _ = device.release_all();
            }
            _ = safety_sleep => {
                println!("🛡️  Watchdog anti-teclas-pegadas: liberando modificadores tras inactividad");
                let _ = device.release_all();
            }
            Ok(_) = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    println!("🧹 Apagando servidor de input: liberando teclas virtuales antes de salir");
                    let _ = device.release_all();
                    break;
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_input_datagram_formats() {
        assert_eq!(
            parse_input_datagram("M:0.50000,0.25000"),
            Some(InputCommand::Move { x: 0.5, y: 0.25 })
        );
        assert_eq!(
            parse_input_datagram("C:0.4,0.6,RIGHT"),
            Some(InputCommand::Click {
                x: Some(0.4),
                y: Some(0.6),
                button: MouseButton::Right,
                state: None,
            })
        );
        assert_eq!(
            parse_input_datagram("C:0.4,0.6,MIDDLE,1"),
            Some(InputCommand::Click {
                x: Some(0.4),
                y: Some(0.6),
                button: MouseButton::Middle,
                state: Some(true),
            })
        );
        assert_eq!(
            parse_input_datagram("K:125:1"),
            Some(InputCommand::Key {
                key_code: 125,
                state: 1
            })
        );
        assert_eq!(
            parse_input_datagram("W:0,-1"),
            Some(InputCommand::Wheel { dx: 0, dy: -1 })
        );
        assert_eq!(
            parse_input_datagram("SET_MONITOR:HDMI-A-1"),
            Some(InputCommand::SetMonitor("HDMI-A-1".to_string()))
        );
        assert_eq!(
            parse_input_datagram("SET_QUALITY:low"),
            Some(InputCommand::SetQuality(StreamQuality::Low))
        );
        assert_eq!(
            parse_input_datagram("SET_QUALITY:balanced"),
            Some(InputCommand::SetQuality(StreamQuality::Balanced))
        );
        assert_eq!(
            parse_input_datagram("SET_QUALITY:high"),
            Some(InputCommand::SetQuality(StreamQuality::High))
        );
        assert_eq!(
            parse_input_datagram("RELEASE_ALL"),
            Some(InputCommand::ReleaseAll)
        );
        assert_eq!(
            parse_input_datagram("RESET_INPUT"),
            Some(InputCommand::ReleaseAll)
        );
    }

    #[test]
    fn coalesces_burst_moves_without_dropping_clicks_wheel_or_keys() {
        let batch = vec![
            InputCommand::Move { x: 0.1, y: 0.1 },
            InputCommand::Move { x: 0.2, y: 0.2 },
            InputCommand::Move { x: 0.3, y: 0.3 },
            InputCommand::Wheel { dx: 0, dy: 1 },
            InputCommand::Move { x: 0.4, y: 0.4 },
            InputCommand::Move { x: 0.5, y: 0.5 },
            InputCommand::Click {
                x: Some(0.55),
                y: Some(0.55),
                button: MouseButton::Left,
                state: Some(true),
            },
            InputCommand::Key {
                key_code: 28,
                state: 1,
            },
            InputCommand::ReleaseAll,
            InputCommand::Move { x: 0.7, y: 0.7 },
            InputCommand::Move { x: 0.9, y: 0.8 },
        ];

        let coalesced = coalesce_input_batch(batch);
        assert_eq!(
            coalesced,
            vec![
                InputCommand::Move { x: 0.3, y: 0.3 },
                InputCommand::Wheel { dx: 0, dy: 1 },
                InputCommand::Click {
                    x: Some(0.55),
                    y: Some(0.55),
                    button: MouseButton::Left,
                    state: Some(true),
                },
                InputCommand::Key {
                    key_code: 28,
                    state: 1,
                },
                InputCommand::ReleaseAll,
                InputCommand::Move { x: 0.9, y: 0.8 },
            ]
        );
    }
}
