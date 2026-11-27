mod storage;
mod video_decoder;

use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use molex_core::{
    get_tailscale_status_async, race_fastest_candidate, resolve_connection_candidates,
    send_initial_wol_async, send_magic_packet, toggle_tailscale_async, wait_for_wake_async,
    CommandResult, ConnectionCandidate, DesktopMetrics, DeviceProfile, MolexInputClient,
    MolexVideoClient, MonitorInfo, TailscaleStatus, WakeProgress,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;

use crate::storage::{normalize_stream_quality, DesktopSettings, PersistedStore};
use crate::video_decoder::{StreamStats, VideoEndpointInfo, VideoPipeline};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionSummary {
    pub device: DeviceProfile,
    pub host_used: String,
    pub via_tailscale: bool,
    pub route_rtt_ms: Option<u32>,
    pub ssh_connected: bool,
    pub ssh_error: Option<String>,
    pub monitors: Vec<MonitorInfo>,
    pub cwd: String,
    pub video_endpoint: VideoEndpointInfo,
}

pub struct AppState {
    pub store: StdMutex<PersistedStore>,
    pub active_device: StdMutex<Option<DeviceProfile>>,
    pub active_host: StdMutex<Option<String>>,
    pub active_wakes: Arc<StdMutex<HashSet<String>>>,
    pub input_client: Arc<StdMutex<Option<Arc<MolexInputClient>>>>,
    pub ssh_client: AsyncMutex<Option<Arc<MolexVideoClient>>>,
    pub video_pipeline: Arc<VideoPipeline>,
}

async fn pick_fastest_candidate(
    candidates: &[ConnectionCandidate],
    ssh_port: u16,
    video_port: u16,
) -> (ConnectionCandidate, Option<u32>) {
    if candidates.is_empty() {
        return (
            ConnectionCandidate {
                host: String::new(),
                via_tailscale: false,
            },
            None,
        );
    }
    if let Some(winner) =
        race_fastest_candidate(candidates, video_port, ssh_port, Duration::from_millis(400)).await
    {
        return (
            winner.candidate,
            if winner.rtt_ms > 0 {
                Some(winner.rtt_ms)
            } else {
                None
            },
        );
    }
    // Fallback al candidato LAN primero si existe, o al primero disponible
    let fallback = candidates
        .iter()
        .find(|c| !c.via_tailscale)
        .unwrap_or(&candidates[0])
        .clone();
    (fallback, None)
}

#[tauri::command]
fn list_devices(state: State<'_, AppState>) -> Result<Vec<DeviceProfile>, String> {
    let guard = state.store.lock().map_err(|e| e.to_string())?;
    Ok(guard.list_devices())
}

#[tauri::command]
fn save_device(
    state: State<'_, AppState>,
    device: DeviceProfile,
) -> Result<Vec<DeviceProfile>, String> {
    let mut guard = state.store.lock().map_err(|e| e.to_string())?;
    guard.upsert_device(device)
}

#[tauri::command]
fn delete_device(
    state: State<'_, AppState>,
    device_id: String,
) -> Result<Vec<DeviceProfile>, String> {
    let mut guard = state.store.lock().map_err(|e| e.to_string())?;
    guard.delete_device(&device_id)
}

#[tauri::command]
fn get_settings(state: State<'_, AppState>) -> Result<DesktopSettings, String> {
    let guard = state.store.lock().map_err(|e| e.to_string())?;
    Ok(guard.get_settings())
}

#[tauri::command]
fn save_settings(
    state: State<'_, AppState>,
    settings: DesktopSettings,
) -> Result<DesktopSettings, String> {
    let mut guard = state.store.lock().map_err(|e| e.to_string())?;
    guard.save_settings(settings)
}

#[tauri::command]
async fn get_tailscale_status() -> Result<TailscaleStatus, String> {
    get_tailscale_status_async().await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn toggle_tailscale(enable: bool) -> Result<TailscaleStatus, String> {
    toggle_tailscale_async(enable)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn send_wol(mac: String, broadcast_ip: Option<String>) -> Result<(), String> {
    let bcast = broadcast_ip.unwrap_or_else(|| "255.255.255.255".to_string());
    tokio::task::spawn_blocking(move || send_magic_packet(&mac, &bcast))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// Envía inmediatamente el Magic Packet WoL (o vía relay SSH) y despacha el sondeo de arranque
/// en segundo plano emitiendo eventos `"wol-progress"`, evitando así el "Request timeout" de WebKitGTK
/// cuando una llamada IPC bloquea durante 60+ segundos.
#[tauri::command]
async fn wake_and_wait_device(
    app: AppHandle,
    state: State<'_, AppState>,
    profile: DeviceProfile,
) -> Result<(), String> {
    let (clean, sent_msg, used_relay) = send_initial_wol_async(&profile)
        .await
        .map_err(|e| e.to_string())?;

    let device_key = if clean.id.is_empty() {
        clean.preferred_host()
    } else {
        clean.id.clone()
    };

    {
        let mut active = state.active_wakes.lock().map_err(|e| e.to_string())?;
        if active.contains(&device_key) {
            return Ok(());
        }
        active.insert(device_key.clone());
    }

    let active_wakes = state.active_wakes.clone();
    let app_clone = app.clone();

    tokio::spawn(async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WakeProgress>();
        let app_for_events = app_clone.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(progress) = rx.recv().await {
                let _ = app_for_events.emit("wol-progress", &progress);
            }
        });

        let _ = wait_for_wake_async(clean, sent_msg, used_relay, Some(tx)).await;
        let _ = forwarder.await;

        if let Ok(mut active) = active_wakes.lock() {
            active.remove(&device_key);
        }
    });

    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MacDetectedEvent {
    pub device_id: String,
    pub mac_address: String,
}

#[tauri::command]
async fn detect_remote_mac(profile: DeviceProfile) -> Result<String, String> {
    let clean = profile.sanitized();
    let ts_status = get_tailscale_status_async().await.ok();
    let candidates = resolve_connection_candidates(&clean, ts_status.as_ref());
    if candidates.is_empty() {
        return Err("Debes proporcionar una IP LAN o IP Tailscale".to_string());
    }

    let (selected, _) =
        pick_fastest_candidate(&candidates, clean.ssh_port, clean.video_port).await;
    let mut target_profile = clean.clone();
    target_profile.host = selected.host.clone();

    let mut ssh = MolexVideoClient::from_device(target_profile);
    if let Err(first_err) = ssh.connect_async().await {
        if let Some(fallback) = candidates.iter().find(|c| c.host != selected.host) {
            let mut fb_profile = clean.clone();
            fb_profile.host = fallback.host.clone();
            let fb_ssh = MolexVideoClient::from_device(fb_profile);
            fb_ssh
                .connect_async()
                .await
                .map_err(|_| first_err.to_string())?;
            ssh = fb_ssh;
        } else {
            return Err(first_err.to_string());
        }
    }

    let mac_res = ssh.detect_remote_mac_async().await;
    ssh.disconnect_async().await;
    mac_res.map_err(|e| e.to_string())
}

#[tauri::command]
async fn connect_device(
    app: AppHandle,
    state: State<'_, AppState>,
    profile: DeviceProfile,
) -> Result<ConnectionSummary, String> {
    let clean = profile.sanitized();
    let ts_status = get_tailscale_status_async().await.ok();
    let candidates = resolve_connection_candidates(&clean, ts_status.as_ref());
    if candidates.is_empty() {
        return Err("Debes proporcionar una IP LAN o IP Tailscale".to_string());
    }

    // Sondeo TCP paralelo (400 ms en puerto de video 9091): elige LAN directa si ambos están en la misma red
    let (selected, route_rtt_ms) =
        pick_fastest_candidate(&candidates, clean.ssh_port, clean.video_port).await;
    let mut host = selected.host.clone();
    let mut via_tailscale = selected.via_tailscale;

    let (decoder_threads, stream_quality) = state
        .store
        .lock()
        .map(|s| {
            let cfg = s.get_settings();
            (cfg.decoder_threads, cfg.stream_quality)
        })
        .unwrap_or_else(|_| (4, "balanced".to_string()));

    // Cerrar sesión previa liberando primero todos los modificadores en el host previo
    if let Some(prev_input) = state.input_client.lock().ok().and_then(|mut g| g.take()) {
        prev_input.send_release_all();
    }
    if let Some(prev_ssh) = state.ssh_client.lock().await.take() {
        prev_ssh.disconnect_async().await;
    }
    state.video_pipeline.stop_stream();

    // Conectar SSH (priorizando la ruta ganadora y haciendo fallback automático al secundario si falla)
    let mut connect_profile = clean.clone();
    connect_profile.host = host.clone();
    let mut ssh = MolexVideoClient::from_device(connect_profile);
    let mut ssh_connected = false;
    let mut ssh_error = None;
    let mut monitors = Vec::new();
    let mut cwd = String::new();

    match ssh.connect_async().await {
        Ok(()) => {
            ssh_connected = true;
            cwd = ssh.current_dir_async().await;
            if let Ok(mons) = ssh.get_monitors_detailed_async().await {
                monitors = mons;
            }
        }
        Err(first_err) => {
            if let Some(fallback) = candidates.iter().find(|c| c.host != host) {
                let mut fb_profile = clean.clone();
                fb_profile.host = fallback.host.clone();
                let fb_ssh = MolexVideoClient::from_device(fb_profile);
                if fb_ssh.connect_async().await.is_ok() {
                    host = fallback.host.clone();
                    via_tailscale = fallback.via_tailscale;
                    ssh = fb_ssh;
                    ssh_connected = true;
                    cwd = ssh.current_dir_async().await;
                    if let Ok(mons) = ssh.get_monitors_detailed_async().await {
                        monitors = mons;
                    }
                } else {
                    ssh_error = Some(first_err.to_string());
                }
            } else {
                ssh_error = Some(first_err.to_string());
            }
        }
    }

    // Cliente UDP de input (puerto 9090): se crea UNA sola vez por sesión y se comparte con el puente WebSocket
    let input = MolexInputClient::new_with_port(host.clone(), clean.input_port)
        .map_err(|e| e.to_string())?;
    // Asegurar teclado virtual limpio en el host y enviar el perfil de calidad preferido antes de abrir video
    input.send_release_all();
    input.send_set_quality(&stream_quality);

    if let Ok(mut guard) = state.input_client.lock() {
        *guard = Some(input);
    }
    if let Ok(mut guard) = state.active_device.lock() {
        *guard = Some(clean.clone());
    }
    if let Ok(mut guard) = state.active_host.lock() {
        *guard = Some(host.clone());
    }
    let ssh_for_mac = ssh.clone();
    *state.ssh_client.lock().await = Some(ssh);

    // Breve margen para que el daemon procese SET_QUALITY antes de conectar el stream TLS 1.3
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Iniciar pipeline de decodificación H.264 sobre TLS 1.3 / TCP (puerto 9091)
    state
        .video_pipeline
        .start_stream(host.clone(), clean.video_port, decoder_threads);

    // Autodetección silenciosa de MAC Ethernet en segundo plano si aún no estaba guardada
    if ssh_connected && clean.mac_address.is_none() && !clean.id.trim().is_empty() {
        let device_id = clean.id.clone();
        let app_handle = app.clone();
        tokio::spawn(async move {
            if let Ok(mac) = ssh_for_mac.detect_remote_mac_async().await {
                let st = app_handle.state::<AppState>();
                let mut updated_saved = false;
                if let Ok(mut store) = st.store.lock() {
                    if let Some(mut existing) = store
                        .list_devices()
                        .into_iter()
                        .find(|d| d.id == device_id)
                    {
                        if existing
                            .mac_address
                            .as_deref()
                            .map(str::trim)
                            .unwrap_or("")
                            .is_empty()
                        {
                            existing.mac_address = Some(mac.clone());
                            if store.upsert_device(existing).is_ok() {
                                updated_saved = true;
                            }
                        }
                    }
                }
                if updated_saved {
                    if let Ok(mut active_guard) = st.active_device.lock() {
                        if let Some(ref mut dev) = *active_guard {
                            if dev.id == device_id {
                                dev.mac_address = Some(mac.clone());
                            }
                        }
                    }
                    let _ = app_handle.emit(
                        "device-mac-detected",
                        &MacDetectedEvent {
                            device_id,
                            mac_address: mac,
                        },
                    );
                }
            }
        });
    }

    Ok(ConnectionSummary {
        device: clean,
        host_used: host,
        via_tailscale,
        route_rtt_ms,
        ssh_connected,
        ssh_error,
        monitors,
        cwd,
        video_endpoint: state.video_pipeline.endpoint_info(),
    })
}

#[tauri::command]
async fn disconnect_device(state: State<'_, AppState>) -> Result<(), String> {
    // Liberar explícitamente Super/Shift/Ctrl/Alt y botones ANTES de destruir el socket de input
    let prev_input = state.input_client.lock().ok().and_then(|mut g| g.take());
    if let Some(client) = prev_input {
        let _ = tokio::task::spawn_blocking(move || {
            client.send_release_all();
        })
        .await;
    }
    state.video_pipeline.stop_stream();
    if let Ok(mut guard) = state.active_device.lock() {
        *guard = None;
    }
    if let Ok(mut guard) = state.active_host.lock() {
        *guard = None;
    }
    if let Some(ssh) = state.ssh_client.lock().await.take() {
        ssh.disconnect_async().await;
    }
    Ok(())
}

#[tauri::command]
async fn get_monitors(state: State<'_, AppState>) -> Result<Vec<MonitorInfo>, String> {
    let ssh_opt = state.ssh_client.lock().await.clone();
    let Some(ssh) = ssh_opt else {
        return Err("No hay sesión activa".into());
    };
    ssh.get_monitors_detailed_async()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn switch_monitor(state: State<'_, AppState>, monitor_name: String) -> Result<(), String> {
    let input_opt = state.input_client.lock().ok().and_then(|g| g.clone());
    if let Some(input) = input_opt {
        input.send_set_monitor(&monitor_name);
    }

    let device_opt = state.active_device.lock().ok().and_then(|g| g.clone());
    let host_opt = state.active_host.lock().ok().and_then(|g| g.clone());
    let threads = state
        .store
        .lock()
        .map(|s| s.get_settings().decoder_threads)
        .unwrap_or(4);

    if let Some(dev) = device_opt {
        let host = host_opt.unwrap_or_else(|| dev.preferred_host());
        tokio::time::sleep(Duration::from_millis(120)).await;
        state
            .video_pipeline
            .start_stream(host, dev.video_port, threads);
    }
    Ok(())
}

#[tauri::command]
async fn set_stream_quality(
    state: State<'_, AppState>,
    quality: String,
) -> Result<String, String> {
    let normalized = normalize_stream_quality(&quality);

    let threads = {
        let mut store = state.store.lock().map_err(|e| e.to_string())?;
        let mut settings = store.get_settings();
        settings.stream_quality = normalized.clone();
        let saved = store.save_settings(settings)?;
        saved.decoder_threads
    };

    let input_opt = state.input_client.lock().ok().and_then(|g| g.clone());
    if let Some(input) = input_opt {
        input.send_set_quality(&normalized);
    }

    let device_opt = state.active_device.lock().ok().and_then(|g| g.clone());
    let host_opt = state.active_host.lock().ok().and_then(|g| g.clone());
    if let Some(dev) = device_opt {
        let host = host_opt.unwrap_or_else(|| dev.preferred_host());
        tokio::time::sleep(Duration::from_millis(120)).await;
        state
            .video_pipeline
            .start_stream(host, dev.video_port, threads);
    }

    Ok(normalized)
}

#[tauri::command]
async fn restart_video_stream(state: State<'_, AppState>) -> Result<(), String> {
    let device_opt = state.active_device.lock().ok().and_then(|g| g.clone());
    let host_opt = state.active_host.lock().ok().and_then(|g| g.clone());
    let Some(dev) = device_opt else {
        return Err("No hay dispositivo activo".into());
    };
    let threads = state
        .store
        .lock()
        .map(|s| s.get_settings().decoder_threads)
        .unwrap_or(4);
    let host = host_opt.unwrap_or_else(|| dev.preferred_host());
    state
        .video_pipeline
        .start_stream(host, dev.video_port, threads);
    Ok(())
}

#[tauri::command]
fn get_video_endpoint(state: State<'_, AppState>) -> VideoEndpointInfo {
    state.video_pipeline.endpoint_info()
}

#[tauri::command]
fn get_stream_stats(state: State<'_, AppState>) -> StreamStats {
    state.video_pipeline.get_stats()
}

#[tauri::command]
fn get_latest_video_frame(state: State<'_, AppState>) -> tauri::ipc::Response {
    match state.video_pipeline.get_latest_frame_bytes() {
        Some(bytes) => tauri::ipc::Response::new(bytes),
        None => tauri::ipc::Response::new(Vec::new()),
    }
}

#[tauri::command]
async fn measure_latency(host: String, port: u16) -> Result<u32, String> {
    let target = format!("{}:{}", host.trim(), if port == 0 { 9091 } else { port });
    let start = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(&target))
        .await
        .map_err(|_| "Timeout midiendo latencia".to_string())?
        .map_err(|e| e.to_string())?;
    Ok(start.elapsed().as_millis().max(1) as u32)
}

#[tauri::command]
async fn execute_ssh_command(
    state: State<'_, AppState>,
    command: String,
) -> Result<CommandResult, String> {
    let ssh_opt = state.ssh_client.lock().await.clone();
    let Some(ssh) = ssh_opt else {
        return Err("No hay conexión SSH activa. Conéctate primero desde Dispositivos.".into());
    };
    ssh.execute_command_async(command)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_ssh_cwd(state: State<'_, AppState>) -> Result<String, String> {
    let ssh_opt = state.ssh_client.lock().await.clone();
    let Some(ssh) = ssh_opt else {
        return Ok(String::new());
    };
    Ok(ssh.current_dir_async().await)
}

#[tauri::command]
async fn get_desktop_metrics(state: State<'_, AppState>) -> Result<DesktopMetrics, String> {
    let ssh_opt = state.ssh_client.lock().await.clone();
    let Some(ssh) = ssh_opt else {
        return Err("No hay conexión SSH activa".into());
    };
    ssh.get_desktop_metrics_async()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn input_mouse_move(state: State<'_, AppState>, x_percent: f32, y_percent: f32) {
    if let Ok(guard) = state.input_client.lock() {
        if let Some(ref client) = *guard {
            client.send_move(x_percent, y_percent);
        }
    }
}

#[tauri::command]
fn input_mouse_click(
    state: State<'_, AppState>,
    x_percent: f32,
    y_percent: f32,
    button: String,
) {
    if let Ok(guard) = state.input_client.lock() {
        if let Some(ref client) = *guard {
            client.send_click(x_percent, y_percent, &button);
        }
    }
}

#[tauri::command]
fn input_mouse_button(
    state: State<'_, AppState>,
    x_percent: f32,
    y_percent: f32,
    button: String,
    pressed: bool,
) {
    if let Ok(guard) = state.input_client.lock() {
        if let Some(ref client) = *guard {
            client.send_mouse_button(x_percent, y_percent, &button, pressed);
        }
    }
}

#[tauri::command]
fn input_wheel(state: State<'_, AppState>, dx: i32, dy: i32) {
    if let Ok(guard) = state.input_client.lock() {
        if let Some(ref client) = *guard {
            client.send_wheel(dx, dy);
        }
    }
}

#[tauri::command]
fn input_key(state: State<'_, AppState>, linux_keycode: u16, state_val: i32) {
    if let Ok(guard) = state.input_client.lock() {
        if let Some(ref client) = *guard {
            client.send_key(linux_keycode, state_val);
        }
    }
}

#[tauri::command]
async fn input_key_combo(state: State<'_, AppState>, keycodes: Vec<u16>) -> Result<(), String> {
    let client_opt = state.input_client.lock().ok().and_then(|g| g.clone());
    if let Some(client) = client_opt {
        let _ = tokio::task::spawn_blocking(move || {
            client.send_key_combo(&keycodes);
        })
        .await;
    }
    Ok(())
}

#[tauri::command]
fn input_release_all(state: State<'_, AppState>) {
    if let Ok(guard) = state.input_client.lock() {
        if let Some(ref client) = *guard {
            client.send_release_all();
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .on_window_event(|window, event| {
            // Si el usuario cierra o pierde el foco de Molex con atajos de Niri (p. ej. Super+Shift+Q / Super+1),
            // liberar modificadores en el host para evitar que queden pegados en el compositor remoto.
            match event {
                tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed => {
                    if let Some(st) = window.try_state::<AppState>() {
                        if let Some(client) = st.input_client.lock().ok().and_then(|g| g.clone()) {
                            client.send_release_all();
                        }
                    }
                }
                tauri::WindowEvent::Focused(false) => {
                    if let Some(st) = window.try_state::<AppState>() {
                        if let Some(client) = st.input_client.lock().ok().and_then(|g| g.clone()) {
                            std::thread::spawn(move || client.send_release_all());
                        }
                    }
                }
                _ => {}
            }
        })
        .setup(|app| {
            let input_client = Arc::new(StdMutex::new(None));
            let video_pipeline = VideoPipeline::start_server(input_client.clone());
            let store = PersistedStore::load_default();
            app.manage(AppState {
                store: StdMutex::new(store),
                active_device: StdMutex::new(None),
                active_host: StdMutex::new(None),
                active_wakes: Arc::new(StdMutex::new(HashSet::new())),
                input_client,
                ssh_client: AsyncMutex::new(None),
                video_pipeline,
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_devices,
            save_device,
            delete_device,
            get_settings,
            save_settings,
            get_tailscale_status,
            toggle_tailscale,
            send_wol,
            wake_and_wait_device,
            detect_remote_mac,
            connect_device,
            disconnect_device,
            get_monitors,
            switch_monitor,
            set_stream_quality,
            restart_video_stream,
            get_video_endpoint,
            get_stream_stats,
            get_latest_video_frame,
            measure_latency,
            execute_ssh_command,
            get_ssh_cwd,
            get_desktop_metrics,
            input_mouse_move,
            input_mouse_click,
            input_mouse_button,
            input_wheel,
            input_key,
            input_key_combo,
            input_release_all,
        ])
        .run(tauri::generate_context!())
        .expect("Error ejecutando la aplicación Tauri Molex");
}
