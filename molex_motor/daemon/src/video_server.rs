use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::{watch, RwLock};
use tokio_rustls::TlsAcceptor;

use crate::monitor::{DaemonConfig, QualityPreset, StreamQuality};

const FIRST_FRAME_WATCHDOG: Duration = Duration::from_secs(3);
const TLS_PEEK_TIMEOUT: Duration = Duration::from_millis(250);
// Bloques compactos de 32 KiB con flush inmediato y TCP_NODELAY para minimizar latencia sobre Wi-Fi 2.4 GHz
const STREAM_CHUNK_SIZE: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriSelection {
    pub device_path: String,
    pub vendor: Option<String>,
    pub libva_driver: Option<String>,
    pub has_nvidia: bool,
}

fn is_clean_disconnect(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::UnexpectedEof
    )
}

fn read_dri_vendor(drm_sys_dir: &Path, node_name: &str) -> Option<String> {
    let vendor_path = drm_sys_dir.join(node_name).join("device/vendor");
    std::fs::read_to_string(vendor_path)
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

/// Detecta nodos `/dev/dri/renderD*` con prioridad segura para compositores Wayland híbridos:
/// 1) `renderD128` únicamente si es Intel (`0x8086`), inyectando `LIBVA_DRIVER_NAME=iHD` si no hay override.
/// 2) Cualquier nodo NVIDIA (`0x10de`, p. ej. `renderD129`), priorizado sobre iGPU AMD (`0x1002`).
/// 3) Otros nodos Intel (`0x8086`).
/// 4) Nodos AMD (`0x1002`).
/// 5) Primer `renderD*` restante ordenado alfabéticamente.
pub fn detect_dri_device_from(
    dri_dir: &Path,
    drm_sys_dir: &Path,
    existing_libva_driver: Option<&str>,
) -> Option<DriSelection> {
    let entries = std::fs::read_dir(dri_dir).ok()?;
    let mut nodes: Vec<(String, PathBuf, Option<String>)> = entries
        .filter_map(|res| res.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("renderD") {
                return None;
            }
            let path = entry.path();
            let vendor = read_dri_vendor(drm_sys_dir, &name);
            Some((name, path, vendor))
        })
        .collect();

    if nodes.is_empty() {
        return None;
    }

    let has_nvidia = nodes
        .iter()
        .any(|(_, _, vendor)| vendor.as_deref() == Some("0x10de"));

    fn dri_rank(item: &(String, PathBuf, Option<String>)) -> (u8, &str) {
        match (item.0.as_str(), item.2.as_deref()) {
            ("renderD128", Some("0x8086")) => (0, item.0.as_str()),
            (_, Some("0x10de")) => (1, item.0.as_str()),
            (_, Some("0x8086")) => (2, item.0.as_str()),
            (_, Some("0x1002")) => (3, item.0.as_str()),
            _ => (4, item.0.as_str()),
        }
    }

    nodes.sort_by(|a, b| dri_rank(a).cmp(&dri_rank(b)));

    let (name, path, vendor) = nodes.into_iter().next()?;
    let env_unset = existing_libva_driver
        .map(|v| v.trim().is_empty())
        .unwrap_or(true);
    let libva_driver = if name == "renderD128" && vendor.as_deref() == Some("0x8086") && env_unset {
        Some("iHD".to_string())
    } else {
        None
    };

    Some(DriSelection {
        device_path: path.to_string_lossy().to_string(),
        vendor,
        libva_driver,
        has_nvidia,
    })
}

pub fn detect_dri_device() -> Option<DriSelection> {
    let existing = std::env::var("LIBVA_DRIVER_NAME").ok();
    detect_dri_device_from(
        Path::new("/dev/dri"),
        Path::new("/sys/class/drm"),
        existing.as_deref(),
    )
}

pub fn build_tls_acceptor() -> Result<TlsAcceptor, Box<dyn std::error::Error + Send + Sync>> {
    let certified = rcgen::generate_simple_self_signed(vec![
        "molex.local".to_string(),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ])?;
    let cert_der = certified.cert.der().clone();
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        certified.key_pair.serialize_der(),
    ));

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)?;

    Ok(TlsAcceptor::from(Arc::new(server_config)))
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn effective_preset(quality: StreamQuality) -> QualityPreset {
    let mut preset = quality.preset();
    if let Ok(v) = std::env::var("MOLEX_BITRATE") {
        if let Ok(bps) = v.trim().parse::<u64>() {
            if bps >= 500_000 {
                preset.bitrate_bps = bps;
                preset.maxrate_bps = bps;
                preset.bufsize_bps = (bps / 5).max(300_000);
            }
        }
    }
    preset
}

fn build_wl_screenrec_hw_args(
    monitor: &str,
    session_cfg: &DaemonConfig,
    quality: StreamQuality,
    dri: Option<&DriSelection>,
) -> Vec<String> {
    let preset = effective_preset(quality);
    let mut hw_args: Vec<String> = Vec::new();
    if session_cfg.experimental_vulkan {
        hw_args.push("--experimental-vulkan".to_string());
    }
    if let Some(ref low_power) = session_cfg.low_power {
        hw_args.push(format!("--low-power={}", low_power));
    }
    if let Some(dri_sel) = dri {
        let is_intel_render128 = dri_sel.device_path.ends_with("/renderD128")
            && dri_sel.vendor.as_deref() == Some("0x8086");
        let is_known_gpu = matches!(
            dri_sel.vendor.as_deref(),
            Some("0x10de") | Some("0x8086") | Some("0x1002")
        );
        if is_intel_render128 || is_known_gpu {
            hw_args.push("--dri-device".to_string());
            hw_args.push(dri_sel.device_path.clone());
        }
    }
    if let Some(res) = preset.wl_encode_resolution {
        hw_args.push("--encode-resolution".to_string());
        hw_args.push(res.to_string());
    }
    hw_args.extend([
        "-o".to_string(),
        monitor.to_string(),
        "--codec".to_string(),
        session_cfg.codec.clone(),
        "--bitrate".to_string(),
        preset.wl_bitrate_arg.to_string(),
        "--ffmpeg-encoder-options".to_string(),
        "bf=0".to_string(),
        "--ffmpeg-muxer".to_string(),
        "h264".to_string(),
        "--gop-size".to_string(),
        preset.gop.to_string(),
        "--max-fps".to_string(),
        preset.fps.to_string(),
        "-f".to_string(),
        "/dev/stdout".to_string(),
    ]);
    hw_args
}

fn build_wf_recorder_nvenc_args(monitor: &str, quality: StreamQuality) -> Vec<String> {
    let preset = effective_preset(quality);
    let mut args = vec![
        "-y".to_string(),
        "-o".to_string(),
        monitor.to_string(),
        "-c".to_string(),
        "h264_nvenc".to_string(),
        "-m".to_string(),
        "h264".to_string(),
        "-x".to_string(),
        "yuv420p".to_string(),
        "-r".to_string(),
        preset.fps.to_string(),
        "-b".to_string(),
        "0".to_string(),
    ];
    if let Some(filter) = preset.wf_scale_filter {
        args.push("-F".to_string());
        args.push(filter.to_string());
    }
    args.extend([
        "-p".to_string(),
        "preset=p1".to_string(),
        "-p".to_string(),
        "tune=ull".to_string(),
        "-p".to_string(),
        "zerolatency=1".to_string(),
        "-p".to_string(),
        "bf=0".to_string(),
        "-p".to_string(),
        "delay=0".to_string(),
        "-p".to_string(),
        "forced-idr=1".to_string(),
        "-p".to_string(),
        format!("g={}", preset.gop),
        "-p".to_string(),
        "rc=cbr".to_string(),
        "-p".to_string(),
        format!("b={}", preset.bitrate_bps),
        "-p".to_string(),
        format!("maxrate={}", preset.maxrate_bps),
        "-p".to_string(),
        format!("bufsize={}", preset.bufsize_bps),
        "-f".to_string(),
        "/dev/stdout".to_string(),
    ]);
    args
}

fn build_wf_recorder_x264_args(monitor: &str, quality: StreamQuality) -> Vec<String> {
    let preset = effective_preset(quality);
    let mut args = vec![
        "-y".to_string(),
        "-o".to_string(),
        monitor.to_string(),
        "-c".to_string(),
        "libx264".to_string(),
        "-m".to_string(),
        "h264".to_string(),
        "-x".to_string(),
        "yuv420p".to_string(),
        "-r".to_string(),
        preset.fps.to_string(),
        "-b".to_string(),
        "0".to_string(),
    ];
    if let Some(filter) = preset.wf_scale_filter {
        args.push("-F".to_string());
        args.push(filter.to_string());
    }
    args.extend([
        "-p".to_string(),
        "preset=ultrafast".to_string(),
        "-p".to_string(),
        "tune=zerolatency".to_string(),
        "-p".to_string(),
        "bf=0".to_string(),
        "-p".to_string(),
        format!("g={}", preset.gop),
        "-p".to_string(),
        format!("crf={}", preset.x264_crf),
        "-p".to_string(),
        format!("maxrate={}", preset.maxrate_bps),
        "-p".to_string(),
        format!("bufsize={}", preset.bufsize_bps),
        "-f".to_string(),
        "/dev/stdout".to_string(),
    ]);
    args
}

#[derive(Debug, PartialEq, Eq)]
enum AttemptOutcome {
    StreamedOrClientClosed,
    EarlyZeroBytes,
    FirstFrameTimeout,
    ReconfigRequested,
    SpawnFailed(String),
}

async fn run_encoder_process_with_watchdog<W>(
    program: &str,
    args: &[String],
    libva_driver: Option<&str>,
    writer: &mut W,
    rx: &mut watch::Receiver<u64>,
    peer: std::net::SocketAddr,
    first_frame_timeout: Duration,
) -> AttemptOutcome
where
    W: AsyncWrite + Unpin,
{
    let started = Instant::now();
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);

    if let Some(driver) = libva_driver {
        cmd.env("LIBVA_DRIVER_NAME", driver);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return AttemptOutcome::SpawnFailed(e.to_string()),
    };

    let mut stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return AttemptOutcome::SpawnFailed("No se pudo capturar stdout".into());
        }
    };

    let mut buf = vec![0u8; STREAM_CHUNK_SIZE];

    // Fase 1: Watchdog de primer frame (mata el codificador si no emite bytes en `first_frame_timeout`)
    let first_chunk = tokio::select! {
        res = stdout.read(&mut buf) => Some(res),
        _ = tokio::time::sleep(first_frame_timeout) => None,
        Ok(_) = rx.changed() => {
            println!("🔄 Reconfiguración de monitor/calidad solicitada para {}; reiniciando captura", peer);
            let _ = child.kill().await;
            let _ = child.wait().await;
            return AttemptOutcome::ReconfigRequested;
        }
    };

    let first_bytes = match first_chunk {
        None => {
            eprintln!(
                "⏱️  Watchdog: {} no emitió el primer frame en {} ms (0 bytes); deteniendo proceso y activando fallback...",
                program,
                first_frame_timeout.as_millis()
            );
            let _ = child.kill().await;
            let _ = child.wait().await;
            return AttemptOutcome::FirstFrameTimeout;
        }
        Some(Ok(0)) => {
            println!(
                "⚠️  {} terminó sin emitir datos (0 bytes en {} ms)",
                program,
                started.elapsed().as_millis()
            );
            let _ = child.kill().await;
            let _ = child.wait().await;
            return AttemptOutcome::EarlyZeroBytes;
        }
        Some(Err(e)) => {
            eprintln!("⚠️  Error leyendo primer frame de {}: {}", program, e);
            let _ = child.kill().await;
            let _ = child.wait().await;
            return AttemptOutcome::EarlyZeroBytes;
        }
        Some(Ok(n)) => {
            println!(
                "⚡ Primer bloque H.264 de {} ({} bytes en {} ms)",
                program,
                n,
                started.elapsed().as_millis()
            );
            n
        }
    };

    if let Err(e) = writer.write_all(&buf[..first_bytes]).await {
        if is_clean_disconnect(&e) {
            println!("ℹ️ Cliente {} desconectado limpiamente ({})", peer, e.kind());
        } else {
            eprintln!("⚠️ Error enviando primer frame a {}: {}", peer, e);
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
        return AttemptOutcome::StreamedOrClientClosed;
    }
    let _ = writer.flush().await;

    let mut total_bytes: u64 = first_bytes as u64;

    // Fase 2: Streaming continuo con flush inmediato por bloque (baja latencia TLS 1.3 / TCP)
    let outcome = loop {
        let read_res = tokio::select! {
            res = stdout.read(&mut buf) => res,
            Ok(_) = rx.changed() => {
                println!("🔄 Reconfiguración de monitor/calidad solicitada para {}; reiniciando captura", peer);
                break AttemptOutcome::ReconfigRequested;
            }
        };

        match read_res {
            Ok(0) => {
                println!(
                    "ℹ️ Stream H.264 finalizado limpiamente con {} ({} bytes)",
                    peer, total_bytes
                );
                break AttemptOutcome::StreamedOrClientClosed;
            }
            Ok(n) => {
                if let Err(e) = writer.write_all(&buf[..n]).await {
                    if is_clean_disconnect(&e) {
                        println!("ℹ️ Cliente {} desconectado limpiamente ({})", peer, e.kind());
                    } else {
                        eprintln!("⚠️ Conexión de video cerrada ({}): {}", peer, e);
                    }
                    break AttemptOutcome::StreamedOrClientClosed;
                }
                if let Err(e) = writer.flush().await {
                    if !is_clean_disconnect(&e) {
                        eprintln!("⚠️ Error en flush de video ({}): {}", peer, e);
                    }
                    break AttemptOutcome::StreamedOrClientClosed;
                }
                total_bytes += n as u64;
            }
            Err(e) => {
                eprintln!("⚠️ Error leyendo stdout de {}: {}", program, e);
                break AttemptOutcome::StreamedOrClientClosed;
            }
        }
    };

    let _ = child.kill().await;
    let _ = child.wait().await;
    outcome
}

async fn run_encoder_process<W>(
    program: &str,
    args: &[String],
    libva_driver: Option<&str>,
    writer: &mut W,
    rx: &mut watch::Receiver<u64>,
    peer: std::net::SocketAddr,
) -> AttemptOutcome
where
    W: AsyncWrite + Unpin,
{
    run_encoder_process_with_watchdog(
        program,
        args,
        libva_driver,
        writer,
        rx,
        peer,
        FIRST_FRAME_WATCHDOG,
    )
    .await
}

fn should_trigger_fallback(outcome: &AttemptOutcome) -> bool {
    matches!(
        outcome,
        AttemptOutcome::EarlyZeroBytes
            | AttemptOutcome::FirstFrameTimeout
            | AttemptOutcome::SpawnFailed(_)
    )
}

async fn serve_video_stream<W>(
    writer: &mut W,
    monitor: &str,
    quality: StreamQuality,
    session_cfg: &DaemonConfig,
    rx: &mut watch::Receiver<u64>,
    peer: std::net::SocketAddr,
) where
    W: AsyncWrite + Unpin,
{
    let dri = detect_dri_device();
    let has_nvidia = dri.as_ref().map(|d| d.has_nvidia).unwrap_or(false);
    let libva_driver = dri.as_ref().and_then(|d| d.libva_driver.as_deref());
    let preset = effective_preset(quality);

    // 1. Intento principal: wl-screenrec con selección DRI correcta y límite de bitrate/resolución
    let hw_args = build_wl_screenrec_hw_args(monitor, session_cfg, quality, dri.as_ref());
    println!(
        "🎬 Lanzando wl-screenrec (HW, calidad={}) en monitor '{}': {:?} (LIBVA_DRIVER_NAME={:?}, has_nvidia={})",
        quality.as_str(),
        monitor,
        hw_args,
        libva_driver,
        has_nvidia
    );

    let first = run_encoder_process("wl-screenrec", &hw_args, libva_driver, writer, rx, peer).await;
    if let AttemptOutcome::SpawnFailed(ref e) = first {
        eprintln!("❌ Error al iniciar wl-screenrec (HW): {}", e);
    }

    if !should_trigger_fallback(&first) {
        return;
    }

    // 2. Fallback preferido con wf-recorder: primero h264_nvenc si hay NVIDIA (0x10de), luego libx264
    if let Some(wf_bin) = find_in_path("wf-recorder") {
        let wf_path = wf_bin.to_string_lossy().to_string();

        if has_nvidia {
            let nvenc_args = build_wf_recorder_nvenc_args(monitor, quality);
            println!(
                "🚀 Fallback hardware NVIDIA (wf-recorder h264_nvenc, calidad={}) en '{}': {:?}",
                quality.as_str(),
                monitor,
                nvenc_args
            );
            let nvenc_res =
                run_encoder_process(&wf_path, &nvenc_args, None, writer, rx, peer).await;
            if let AttemptOutcome::SpawnFailed(ref e) = nvenc_res {
                eprintln!("❌ Error al iniciar wf-recorder (h264_nvenc): {}", e);
            }
            if !should_trigger_fallback(&nvenc_res) {
                return;
            }
        }

        let x264_args = build_wf_recorder_x264_args(monitor, quality);
        println!(
            "🛟 Fallback software (wf-recorder libx264, calidad={}) en '{}': {:?}",
            quality.as_str(),
            monitor,
            x264_args
        );
        let x264_res = run_encoder_process(&wf_path, &x264_args, None, writer, rx, peer).await;
        if !should_trigger_fallback(&x264_res) {
            return;
        }
    }

    // 3. Último recurso si wf-recorder no está disponible: wl-screenrec --no-hw + libx264
    let mut sw_args = vec![
        "--no-hw".to_string(),
        "-o".to_string(),
        monitor.to_string(),
        "--codec".to_string(),
        "avc".to_string(),
        "--ffmpeg-encoder".to_string(),
        "libx264".to_string(),
        "--ffmpeg-encoder-options".to_string(),
        format!(
            "preset=ultrafast,tune=zerolatency,bf=0,crf={},maxrate={},bufsize={}",
            preset.x264_crf, preset.maxrate_bps, preset.bufsize_bps
        ),
        "--encode-pixfmt".to_string(),
        "yuv420p".to_string(),
        "--ffmpeg-muxer".to_string(),
        "h264".to_string(),
        "--gop-size".to_string(),
        preset.gop.to_string(),
        "--max-fps".to_string(),
        preset.fps.to_string(),
    ];
    if let Some(res) = preset.wl_encode_resolution {
        sw_args.push("--encode-resolution".to_string());
        sw_args.push(res.to_string());
    }
    sw_args.extend(["-f".to_string(), "/dev/stdout".to_string()]);

    println!(
        "🛟 Último fallback software (wl-screenrec --no-hw libx264, calidad={}) en '{}': {:?}",
        quality.as_str(),
        monitor,
        sw_args
    );
    let _ = run_encoder_process("wl-screenrec", &sw_args, None, writer, rx, peer).await;
}

pub async fn start_video_server(
    addr: &str,
    target_output: Arc<RwLock<String>>,
    target_quality: Arc<RwLock<StreamQuality>>,
    reconfig_rx: watch::Receiver<u64>,
    release_all_tx: watch::Sender<u64>,
    config: DaemonConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(addr).await?;
    let tls_acceptor = build_tls_acceptor().map_err(|e| {
        std::io::Error::new(
            ErrorKind::Other,
            format!("No se pudo inicializar TLS 1.3: {}", e),
        )
    })?;
    let active_sessions = Arc::new(AtomicUsize::new(0));

    println!(
        "📺 Molex H.264 Video Server listo en {} (TLS 1.3 + fallback TCP, calidad={}, codec={}, experimental_vulkan={})",
        addr,
        config.quality.as_str(),
        config.codec,
        config.experimental_vulkan
    );

    if let Some(dri) = detect_dri_device() {
        println!(
            "🎮 DRI detectado: {} (vendor={:?}, LIBVA_DRIVER_NAME={:?}, has_nvidia={})",
            dri.device_path, dri.vendor, dri.libva_driver, dri.has_nvidia
        );
    }

    loop {
        let (mut socket, peer) = listener.accept().await?;
        let _ = socket.set_nodelay(true);
        println!("🎥 Cliente conectado al stream H.264: {}", peer);

        let output_ref = target_output.clone();
        let quality_ref = target_quality.clone();
        let mut rx = reconfig_rx.clone();
        let session_cfg = config.clone();
        let acceptor = tls_acceptor.clone();
        let release_tx = release_all_tx.clone();
        let sessions_ref = active_sessions.clone();

        tokio::spawn(async move {
            // Marcar como vista la configuración vigente antes de leerla para que `rx.changed()`
            // solo reaccione a cambios futuros durante esta sesión (y no a SET_QUALITY/SET_MONITOR previos).
            let _ = rx.borrow_and_update();
            let monitor = output_ref.read().await.clone();
            let quality = *quality_ref.read().await;

            // Detección instantánea de TLS ClientHello (0x16 0x03), sondas TCP (EOF inmediato) y clientes legacy
            let mut peek_buf = [0u8; 2];
            let is_tls =
                match tokio::time::timeout(TLS_PEEK_TIMEOUT, socket.peek(&mut peek_buf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) => {
                        // Sonda TCP de latencia/ruta cerrada inmediatamente: no lanzar codificador
                        return;
                    }
                    Ok(Ok(n)) if n >= 2 && peek_buf[0] == 0x16 && peek_buf[1] == 0x03 => true,
                    _ => false,
                };

            sessions_ref.fetch_add(1, Ordering::SeqCst);

            if is_tls {
                match acceptor.accept(socket).await {
                    Ok(mut tls_stream) => {
                        let (_, server_conn) = tls_stream.get_ref();
                        println!(
                            "🔒 Stream cifrado {:?} ({:?}) calidad={} con {}",
                            server_conn.protocol_version(),
                            server_conn.negotiated_cipher_suite().map(|c| c.suite()),
                            quality.as_str(),
                            peer
                        );
                        serve_video_stream(
                            &mut tls_stream,
                            &monitor,
                            quality,
                            &session_cfg,
                            &mut rx,
                            peer,
                        )
                        .await;
                        let _ = tls_stream.shutdown().await;
                    }
                    Err(e) => {
                        eprintln!("❌ Fallo en handshake TLS con {}: {}", peer, e);
                    }
                }
            } else {
                println!(
                    "🔓 Cliente legacy sin ClientHello TLS ({}, calidad={}); usando TCP directo",
                    peer,
                    quality.as_str()
                );
                serve_video_stream(
                    &mut socket,
                    &monitor,
                    quality,
                    &session_cfg,
                    &mut rx,
                    peer,
                )
                .await;
                let _ = socket.shutdown().await;
            }

            let remaining = sessions_ref.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
            if remaining == 0 {
                // Al cerrar la última sesión remota, liberar de inmediato cualquier modificador virtual (Super/Shift/Ctrl/Alt)
                let next = release_tx.borrow().wrapping_add(1);
                let _ = release_tx.send(next);
            }

            println!("🔌 Sesión H.264 cerrada con {}", peer);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dri_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "molex_dri_test_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dri = base.join("dri");
        let drm = base.join("drm");
        std::fs::create_dir_all(&dri).unwrap();
        std::fs::create_dir_all(&drm).unwrap();
        (base, dri, drm)
    }

    #[test]
    fn detects_intel_render_d128_and_sets_ihd() {
        let (base, dri, drm) = temp_dri_fixture("intel_nvidia");
        std::fs::create_dir_all(drm.join("renderD128/device")).unwrap();
        std::fs::create_dir_all(drm.join("renderD129/device")).unwrap();
        std::fs::write(dri.join("renderD128"), b"").unwrap();
        std::fs::write(dri.join("renderD129"), b"").unwrap();
        std::fs::write(drm.join("renderD128/device/vendor"), b"0x8086\n").unwrap();
        std::fs::write(drm.join("renderD129/device/vendor"), b"0x10de\n").unwrap();

        let sel = detect_dri_device_from(&dri, &drm, None).unwrap();
        assert!(sel.device_path.ends_with("renderD128"));
        assert_eq!(sel.vendor.as_deref(), Some("0x8086"));
        assert_eq!(sel.libva_driver.as_deref(), Some("iHD"));
        assert!(sel.has_nvidia);

        let sel_override = detect_dri_device_from(&dri, &drm, Some("i965")).unwrap();
        assert_eq!(sel_override.libva_driver, None);

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn prioritizes_nvidia_over_amd_igpu() {
        let (base, dri, drm) = temp_dri_fixture("amd_nvidia");
        std::fs::create_dir_all(drm.join("renderD128/device")).unwrap();
        std::fs::create_dir_all(drm.join("renderD129/device")).unwrap();
        std::fs::write(dri.join("renderD128"), b"").unwrap();
        std::fs::write(dri.join("renderD129"), b"").unwrap();
        std::fs::write(drm.join("renderD128/device/vendor"), b"0x1002\n").unwrap();
        std::fs::write(drm.join("renderD129/device/vendor"), b"0x10de\n").unwrap();

        let sel = detect_dri_device_from(&dri, &drm, None).unwrap();
        assert!(sel.device_path.ends_with("renderD129"));
        assert_eq!(sel.vendor.as_deref(), Some("0x10de"));
        assert_eq!(sel.libva_driver, None);
        assert!(sel.has_nvidia);

        let cfg = DaemonConfig::default();
        let hw_args =
            build_wl_screenrec_hw_args("HDMI-A-2", &cfg, StreamQuality::Balanced, Some(&sel));
        let dri_idx = hw_args.iter().position(|a| a == "--dri-device").unwrap();
        assert!(hw_args[dri_idx + 1].ends_with("renderD129"));
        assert!(hw_args.contains(&"bf=0".to_string()));

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn builds_quality_presets_with_zero_bframes_and_scaling() {
        let low_nvenc = build_wf_recorder_nvenc_args("HDMI-A-2", StreamQuality::Low);
        assert!(low_nvenc.contains(&"-y".to_string()));
        assert!(low_nvenc.contains(&"bf=0".to_string()));
        assert!(low_nvenc.contains(&"b=2500000".to_string()));
        assert!(low_nvenc.contains(&"30".to_string()));
        assert!(low_nvenc.iter().any(|a| a.contains("scale=1280:-2")));

        let bal_nvenc = build_wf_recorder_nvenc_args("HDMI-A-2", StreamQuality::Balanced);
        assert!(bal_nvenc.contains(&"b=5000000".to_string()));
        assert!(bal_nvenc.iter().any(|a| a.contains("min(1920")));

        let high_nvenc = build_wf_recorder_nvenc_args("HDMI-A-2", StreamQuality::High);
        assert!(high_nvenc.contains(&"b=10000000".to_string()));
        assert!(high_nvenc.contains(&"60".to_string()));
        assert!(!high_nvenc.contains(&"-F".to_string()));

        let low_x264 = build_wf_recorder_x264_args("HDMI-A-2", StreamQuality::Low);
        assert!(low_x264.contains(&"libx264".to_string()));
        assert!(low_x264.contains(&"preset=ultrafast".to_string()));
        assert!(low_x264.contains(&"tune=zerolatency".to_string()));
        assert!(low_x264.contains(&"bf=0".to_string()));
        assert!(low_x264.contains(&"maxrate=2500000".to_string()));
        assert!(low_x264.iter().any(|a| a.contains("scale=1280:-2")));
    }

    #[test]
    fn builds_tls13_acceptor_successfully() {
        assert!(build_tls_acceptor().is_ok());
    }

    #[tokio::test]
    async fn watchdog_kills_stalled_encoder_producing_zero_bytes() {
        let mut sink = tokio::io::sink();
        let (_tx, mut rx) = watch::channel(0u64);
        let peer: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let args = vec!["10".to_string()];

        let started = Instant::now();
        let outcome = run_encoder_process_with_watchdog(
            "sleep",
            &args,
            None,
            &mut sink,
            &mut rx,
            peer,
            Duration::from_millis(200),
        )
        .await;

        assert_eq!(outcome, AttemptOutcome::FirstFrameTimeout);
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
