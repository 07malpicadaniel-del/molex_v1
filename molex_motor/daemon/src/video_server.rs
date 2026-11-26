use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::{watch, RwLock};
use tokio_rustls::TlsAcceptor;

use crate::monitor::DaemonConfig;

const FIRST_FRAME_WATCHDOG: Duration = Duration::from_secs(3);
const TLS_PEEK_TIMEOUT: Duration = Duration::from_millis(250);
const STREAM_CHUNK_SIZE: usize = 64 * 1024;
const DEFAULT_NVENC_BITRATE_BPS: u64 = 10_000_000;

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

fn configured_nvenc_bitrate_bps() -> u64 {
    std::env::var("MOLEX_BITRATE")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&bps| bps >= 1_000_000)
        .unwrap_or(DEFAULT_NVENC_BITRATE_BPS)
}

fn build_wl_screenrec_hw_args(
    monitor: &str,
    session_cfg: &DaemonConfig,
    dri: Option<&DriSelection>,
) -> Vec<String> {
    let mut hw_args: Vec<String> = Vec::new();
    if session_cfg.experimental_vulkan {
        hw_args.push("--experimental-vulkan".to_string());
    }
    if let Some(ref low_power) = session_cfg.low_power {
        hw_args.push(format!("--low-power={}", low_power));
    }
    if let Some(dri_sel) = dri {
        let is_intel_render128 =
            dri_sel.device_path.ends_with("/renderD128") && dri_sel.vendor.as_deref() == Some("0x8086");
        let is_known_gpu = matches!(
            dri_sel.vendor.as_deref(),
            Some("0x10de") | Some("0x8086") | Some("0x1002")
        );
        if is_intel_render128 || is_known_gpu {
            hw_args.push("--dri-device".to_string());
            hw_args.push(dri_sel.device_path.clone());
        }
    }
    hw_args.extend([
        "-o".to_string(),
        monitor.to_string(),
        "--codec".to_string(),
        session_cfg.codec.clone(),
        "--ffmpeg-muxer".to_string(),
        "h264".to_string(),
        "--gop-size".to_string(),
        session_cfg.gop_size.to_string(),
        "--max-fps".to_string(),
        session_cfg.fps.to_string(),
        "-f".to_string(),
        "/dev/stdout".to_string(),
    ]);
    hw_args
}

fn build_wf_recorder_nvenc_args(monitor: &str, session_cfg: &DaemonConfig) -> Vec<String> {
    let bitrate = configured_nvenc_bitrate_bps();
    let maxrate = (bitrate * 6) / 5;
    let bufsize = (bitrate / 5).max(1_000_000);
    vec![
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
        session_cfg.fps.to_string(),
        "-b".to_string(),
        "0".to_string(),
        "-p".to_string(),
        "preset=p1".to_string(),
        "-p".to_string(),
        "tune=ull".to_string(),
        "-p".to_string(),
        "zerolatency=1".to_string(),
        "-p".to_string(),
        "delay=0".to_string(),
        "-p".to_string(),
        "forced-idr=1".to_string(),
        "-p".to_string(),
        format!("g={}", session_cfg.gop_size),
        "-p".to_string(),
        "rc=cbr".to_string(),
        "-p".to_string(),
        format!("b={}", bitrate),
        "-p".to_string(),
        format!("maxrate={}", maxrate),
        "-p".to_string(),
        format!("bufsize={}", bufsize),
        "-f".to_string(),
        "/dev/stdout".to_string(),
    ]
}

fn build_wf_recorder_x264_args(monitor: &str, session_cfg: &DaemonConfig) -> Vec<String> {
    vec![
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
        session_cfg.fps.to_string(),
        "-b".to_string(),
        "0".to_string(),
        "-p".to_string(),
        "preset=ultrafast".to_string(),
        "-p".to_string(),
        "tune=zerolatency".to_string(),
        "-p".to_string(),
        format!("g={}", session_cfg.gop_size),
        "-f".to_string(),
        "/dev/stdout".to_string(),
    ]
}

#[derive(Debug, PartialEq, Eq)]
enum AttemptOutcome {
    StreamedOrClientClosed,
    EarlyZeroBytes,
    FirstFrameTimeout,
    MonitorSwitched,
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
            println!("🔄 Cambio de monitor solicitado para {}; reiniciando captura", peer);
            let _ = child.kill().await;
            let _ = child.wait().await;
            return AttemptOutcome::MonitorSwitched;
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

    // Enviar y vaciar de inmediato el primer bloque (SPS/PPS/IDR) para arranque instantáneo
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
                println!("🔄 Cambio de monitor solicitado para {}; reiniciando captura", peer);
                break AttemptOutcome::MonitorSwitched;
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
    session_cfg: &DaemonConfig,
    rx: &mut watch::Receiver<u64>,
    peer: std::net::SocketAddr,
) where
    W: AsyncWrite + Unpin,
{
    let dri = detect_dri_device();
    let has_nvidia = dri.as_ref().map(|d| d.has_nvidia).unwrap_or(false);
    let libva_driver = dri.as_ref().and_then(|d| d.libva_driver.as_deref());

    // 1. Intento principal: wl-screenrec con selección DRI correcta (Intel renderD128 o NVIDIA)
    let hw_args = build_wl_screenrec_hw_args(monitor, session_cfg, dri.as_ref());
    println!(
        "🎬 Lanzando wl-screenrec (HW) en monitor '{}': {:?} (LIBVA_DRIVER_NAME={:?}, has_nvidia={})",
        monitor, hw_args, libva_driver, has_nvidia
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
            let nvenc_args = build_wf_recorder_nvenc_args(monitor, session_cfg);
            println!(
                "🚀 Fallback hardware NVIDIA (wf-recorder h264_nvenc) en '{}': {:?}",
                monitor, nvenc_args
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

        let x264_args = build_wf_recorder_x264_args(monitor, session_cfg);
        println!(
            "🛟 Fallback software (wf-recorder libx264 ultrafast/zerolatency) en '{}': {:?}",
            monitor, x264_args
        );
        let x264_res = run_encoder_process(&wf_path, &x264_args, None, writer, rx, peer).await;
        if !should_trigger_fallback(&x264_res) {
            return;
        }
    }

    // 3. Último recurso si wf-recorder no está disponible: wl-screenrec --no-hw + libx264
    let sw_args = vec![
        "--no-hw".to_string(),
        "-o".to_string(),
        monitor.to_string(),
        "--codec".to_string(),
        "avc".to_string(),
        "--ffmpeg-encoder".to_string(),
        "libx264".to_string(),
        "--ffmpeg-encoder-options".to_string(),
        "preset=ultrafast,tune=zerolatency".to_string(),
        "--encode-pixfmt".to_string(),
        "yuv420p".to_string(),
        "--ffmpeg-muxer".to_string(),
        "h264".to_string(),
        "--gop-size".to_string(),
        session_cfg.gop_size.to_string(),
        "--max-fps".to_string(),
        session_cfg.fps.to_string(),
        "-f".to_string(),
        "/dev/stdout".to_string(),
    ];

    println!(
        "🛟 Último fallback software (wl-screenrec --no-hw libx264) en '{}': {:?}",
        monitor, sw_args
    );
    let _ = run_encoder_process("wl-screenrec", &sw_args, None, writer, rx, peer).await;
}

pub async fn start_video_server(
    addr: &str,
    target_output: Arc<RwLock<String>>,
    monitor_rx: watch::Receiver<u64>,
    config: DaemonConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(addr).await?;
    let tls_acceptor = build_tls_acceptor().map_err(|e| {
        std::io::Error::new(
            ErrorKind::Other,
            format!("No se pudo inicializar TLS 1.3: {}", e),
        )
    })?;

    println!(
        "📺 Molex H.264 Video Server listo en {} (TLS 1.3 + fallback TCP, codec={}, gop={}, max_fps={}, experimental_vulkan={})",
        addr, config.codec, config.gop_size, config.fps, config.experimental_vulkan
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
        let mut rx = monitor_rx.clone();
        let session_cfg = config.clone();
        let acceptor = tls_acceptor.clone();

        tokio::spawn(async move {
            let monitor = output_ref.read().await.clone();

            // Detección instantánea de TLS ClientHello (0x16 0x03), sondas TCP (EOF inmediato) y clientes legacy
            let mut peek_buf = [0u8; 2];
            let is_tls = match tokio::time::timeout(TLS_PEEK_TIMEOUT, socket.peek(&mut peek_buf)).await
            {
                Ok(Ok(0)) | Ok(Err(_)) => {
                    // Sonda TCP de latencia/disponibilidad cerrada inmediatamente: no lanzar codificador
                    return;
                }
                Ok(Ok(n)) if n >= 2 && peek_buf[0] == 0x16 && peek_buf[1] == 0x03 => true,
                _ => false,
            };

            if is_tls {
                match acceptor.accept(socket).await {
                    Ok(mut tls_stream) => {
                        let (_, server_conn) = tls_stream.get_ref();
                        println!(
                            "🔒 Stream cifrado {:?} ({:?}) con {}",
                            server_conn.protocol_version(),
                            server_conn
                                .negotiated_cipher_suite()
                                .map(|c| c.suite()),
                            peer
                        );
                        serve_video_stream(&mut tls_stream, &monitor, &session_cfg, &mut rx, peer)
                            .await;
                        let _ = tls_stream.shutdown().await;
                    }
                    Err(e) => {
                        eprintln!("❌ Fallo en handshake TLS con {}: {}", peer, e);
                    }
                }
            } else {
                println!(
                    "🔓 Cliente legacy sin ClientHello TLS ({}); usando TCP directo (protegido por Tailscale)",
                    peer
                );
                serve_video_stream(&mut socket, &monitor, &session_cfg, &mut rx, peer).await;
                let _ = socket.shutdown().await;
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

        // Si el usuario ya definió LIBVA_DRIVER_NAME, no se sobreescribe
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
        assert!(
            sel.device_path.ends_with("renderD129"),
            "Debe priorizar renderD129 (NVIDIA) sobre renderD128 (AMD), obtuvo {}",
            sel.device_path
        );
        assert_eq!(sel.vendor.as_deref(), Some("0x10de"));
        assert_eq!(sel.libva_driver, None);
        assert!(sel.has_nvidia);

        let cfg = DaemonConfig::default();
        let hw_args = build_wl_screenrec_hw_args("HDMI-A-2", &cfg, Some(&sel));
        let dri_idx = hw_args.iter().position(|a| a == "--dri-device").unwrap();
        assert!(hw_args[dri_idx + 1].ends_with("renderD129"));

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn builds_wf_recorder_nvenc_and_x264_args_with_overwrite_flag() {
        let cfg = DaemonConfig::default();
        let nvenc = build_wf_recorder_nvenc_args("HDMI-A-2", &cfg);
        assert!(nvenc.contains(&"-y".to_string()));
        assert!(nvenc.contains(&"h264_nvenc".to_string()));
        assert!(nvenc.contains(&"preset=p1".to_string()));
        assert!(nvenc.contains(&"tune=ull".to_string()));
        assert!(nvenc.contains(&"zerolatency=1".to_string()));

        let x264 = build_wf_recorder_x264_args("HDMI-A-2", &cfg);
        assert!(x264.contains(&"-y".to_string()));
        assert!(x264.contains(&"libx264".to_string()));
        assert!(x264.contains(&"preset=ultrafast".to_string()));
        assert!(x264.contains(&"tune=zerolatency".to_string()));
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
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "El watchdog debe matar el proceso colgado sin esperar los 10s"
        );
    }
}
