use std::ffi::CString;
use std::io::Read;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpeg_next::codec::{self, Id};
use ffmpeg_next::ffi;
use ffmpeg_next::format::Pixel;
use ffmpeg_next::frame::Video as VideoFrame;
use ffmpeg_next::software::scaling::{Context as ScalerContext, Flags as ScalerFlags};
use futures_util::{SinkExt, StreamExt};
use molex_core::MolexInputClient;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, Error as TlsError, SignatureScheme,
};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{watch, Notify};
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::{Bytes, Message};

static FFMPEG_INIT: Once = Once::new();
const WS_ACK_BYTE: u8 = 0x06;
const WS_ACK_TIMEOUT: Duration = Duration::from_millis(250);

type SharedInputClient = Arc<Mutex<Option<Arc<MolexInputClient>>>>;
type LatestFrameSlot = Arc<Mutex<Option<(u64, Bytes)>>>;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StreamStats {
    pub active: bool,
    pub connected: bool,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default)]
    pub hw_accel: String,
    pub host: String,
    pub port: u16,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub decode_ms: f32,
    pub kbps: u32,
    pub frame_seq: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoEndpointInfo {
    pub ws_url: String,
    pub token: String,
    pub stats: StreamStats,
}

struct ParserGuard {
    ptr: *mut ffi::AVCodecParserContext,
}

impl ParserGuard {
    fn new_h264() -> Result<Self, String> {
        let ptr = unsafe { ffi::av_parser_init(ffi::AVCodecID::AV_CODEC_ID_H264) };
        if ptr.is_null() {
            return Err("No se pudo inicializar AVCodecParserContext para H.264".into());
        }
        Ok(Self { ptr })
    }
}

impl Drop for ParserGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ffi::av_parser_close(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

struct HwDeviceGuard {
    ptr: *mut ffi::AVBufferRef,
}

impl Drop for HwDeviceGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ffi::av_buffer_unref(&mut self.ptr) };
        }
    }
}

unsafe extern "C" fn select_vaapi_pixel_format(
    _ctx: *mut ffi::AVCodecContext,
    pix_fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    if pix_fmts.is_null() {
        return ffi::AVPixelFormat::AV_PIX_FMT_NONE;
    }
    let mut p = pix_fmts;
    while *p != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
        if *p == ffi::AVPixelFormat::AV_PIX_FMT_VAAPI {
            return ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
        }
        p = p.add(1);
    }
    *pix_fmts
}

#[cfg(target_os = "linux")]
fn vaapi_render_node_candidates() -> Vec<Option<String>> {
    let mut intel_or_amd = Vec::new();
    let mut others = Vec::new();

    if let Ok(entries) = std::fs::read_dir("/dev/dri") {
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("renderD"))
            .collect();
        names.sort();

        for name in names {
            let vendor = std::fs::read_to_string(
                Path::new("/sys/class/drm").join(&name).join("device/vendor"),
            )
            .ok()
            .map(|s| s.trim().to_ascii_lowercase());
            let dev_path = format!("/dev/dri/{}", name);
            match vendor.as_deref() {
                Some("0x8086") | Some("0x1002") => intel_or_amd.push(Some(dev_path)),
                // Evitamos probar VA-API sobre NVIDIA dGPU primero cuando ya hay iGPU Intel/AMD
                Some("0x10de") => {}
                _ => others.push(Some(dev_path)),
            }
        }
    }

    intel_or_amd.extend(others);
    intel_or_amd.push(None);
    intel_or_amd
}

#[cfg(target_os = "linux")]
fn try_create_vaapi_device() -> Option<HwDeviceGuard> {
    if matches!(
        std::env::var("MOLEX_DISABLE_VAAPI").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    ) {
        return None;
    }

    for candidate in vaapi_render_node_candidates() {
        let mut ptr: *mut ffi::AVBufferRef = std::ptr::null_mut();
        let c_dev = candidate.as_deref().and_then(|s| CString::new(s).ok());
        let dev_ptr = c_dev
            .as_ref()
            .map(|c| c.as_ptr())
            .unwrap_or(std::ptr::null());

        let ret = unsafe {
            ffi::av_hwdevice_ctx_create(
                &mut ptr,
                ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                dev_ptr,
                std::ptr::null_mut(),
                0,
            )
        };
        if ret >= 0 && !ptr.is_null() {
            return Some(HwDeviceGuard { ptr });
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn try_create_vaapi_device() -> Option<HwDeviceGuard> {
    None
}

/// Calcula los hilos óptimos para libavcodec reservando margen para UI/input en CPUs de 2 núcleos (Celeron N4020C).
pub fn compute_decoder_threads(requested: u32, available_cpus: u32, using_vaapi: bool) -> u32 {
    if using_vaapi {
        return 1;
    }
    let cpus = available_cpus.max(1);
    if cpus <= 2 {
        1
    } else {
        requested.clamp(1, (cpus - 1).min(8))
    }
}

struct OpenedDecoder {
    decoder: codec::decoder::Video,
    _hw_guard: Option<HwDeviceGuard>,
    vaapi_enabled: bool,
}

fn open_h264_decoder(decoder_threads: u32, try_vaapi: bool) -> Result<OpenedDecoder, String> {
    let codec = codec::decoder::find(Id::H264)
        .ok_or_else(|| "No se encontró el decodificador H.264 en libavcodec".to_string())?;

    let mut ctx = codec::context::Context::new_with_codec(codec);
    let hw_guard = if try_vaapi {
        try_create_vaapi_device()
    } else {
        None
    };
    let vaapi_enabled = hw_guard.is_some();

    let available_cpus = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(2);
    let effective_threads = compute_decoder_threads(decoder_threads, available_cpus, vaapi_enabled);

    unsafe {
        let raw_ctx = ctx.as_mut_ptr();
        (*raw_ctx).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as i32;
        (*raw_ctx).flags2 |= ffi::AV_CODEC_FLAG2_FAST as i32;
        (*raw_ctx).skip_loop_filter = ffi::AVDiscard::AVDISCARD_NONREF;
        (*raw_ctx).thread_count = effective_threads as i32;
        (*raw_ctx).thread_type = ffi::FF_THREAD_SLICE as i32;
        if let Some(ref guard) = hw_guard {
            (*raw_ctx).hw_device_ctx = ffi::av_buffer_ref(guard.ptr);
            (*raw_ctx).get_format = Some(select_vaapi_pixel_format);
        }
    }

    let decoder = ctx
        .decoder()
        .video()
        .map_err(|e| format!("Error abriendo decodificador H.264: {}", e))?;

    Ok(OpenedDecoder {
        decoder,
        _hw_guard: hw_guard,
        vaapi_enabled,
    })
}

struct ActiveStreamHandle {
    running: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

pub struct VideoPipeline {
    ws_port: u16,
    token: String,
    latest_frame: LatestFrameSlot,
    frame_seq_tx: watch::Sender<u64>,
    stats: Arc<Mutex<StreamStats>>,
    active_handle: Mutex<Option<ActiveStreamHandle>>,
}

impl VideoPipeline {
    pub fn start_server(input_client: SharedInputClient) -> Arc<Self> {
        FFMPEG_INIT.call_once(|| {
            let _ = ffmpeg_next::init();
        });

        let token = uuid::Uuid::new_v4().to_string();
        let latest_frame: LatestFrameSlot = Arc::new(Mutex::new(None));
        let (frame_seq_tx, _) = watch::channel(0u64);
        let stats = Arc::new(Mutex::new(StreamStats::default()));

        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("No se pudo enlazar el servidor WebSocket local de video");
        listener
            .set_nonblocking(true)
            .expect("No se pudo configurar nonblocking en listener WebSocket");
        let ws_port = listener.local_addr().unwrap().port();

        let pipeline = Arc::new(Self {
            ws_port,
            token: token.clone(),
            latest_frame: latest_frame.clone(),
            frame_seq_tx: frame_seq_tx.clone(),
            stats: stats.clone(),
            active_handle: Mutex::new(None),
        });

        tauri::async_runtime::spawn(async move {
            let tokio_listener = match TcpListener::from_std(listener) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("❌ Error convirtiendo listener WebSocket: {}", e);
                    return;
                }
            };

            loop {
                let Ok((stream, _peer)) = tokio_listener.accept().await else {
                    continue;
                };
                let _ = stream.set_nodelay(true);

                let expected_token = token.clone();
                let frames_ref = latest_frame.clone();
                let mut seq_rx = frame_seq_tx.subscribe();
                let input_ref = input_client.clone();

                tokio::spawn(async move {
                    let ws_stream = match accept_hdr_async(
                        stream,
                        |req: &Request, resp: Response| {
                            let authorized = req
                                .uri()
                                .query()
                                .map(|q| {
                                    q.split('&')
                                        .any(|kv| kv == format!("token={}", expected_token))
                                })
                                .unwrap_or(false);
                            if authorized {
                                Ok(resp)
                            } else {
                                Err(Response::builder()
                                    .status(401)
                                    .body(Some("Unauthorized".to_string()))
                                    .unwrap())
                            }
                        },
                    )
                    .await
                    {
                        Ok(ws) => ws,
                        Err(_) => return,
                    };

                    let (mut ws_tx, mut ws_rx) = ws_stream.split();
                    let ack_notify = Arc::new(Notify::new());
                    let ack_tx = ack_notify.clone();
                    let ws_closed = Arc::new(AtomicBool::new(false));
                    let closed_rx = ws_closed.clone();

                    // Lector bidireccional: recibe ACKs de backpressure y datagramas compactos de input (M:, C:, W:, K:)
                    // evitando por completo la serialización JSON de Tauri IPC en cada evento de mouse/teclado.
                    let reader_task = tokio::spawn(async move {
                        while let Some(msg_res) = ws_rx.next().await {
                            match msg_res {
                                Ok(Message::Binary(data)) => {
                                    if data.first() == Some(&WS_ACK_BYTE) {
                                        ack_tx.notify_one();
                                    }
                                }
                                Ok(Message::Text(text)) => {
                                    let s = text.as_str();
                                    if s == "ACK" || s == "A" {
                                        ack_tx.notify_one();
                                    } else if let Some(client) =
                                        input_ref.lock().ok().and_then(|g| g.clone())
                                    {
                                        client.send_datagram_text(s);
                                    }
                                }
                                Ok(Message::Close(_)) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                        closed_rx.store(true, Ordering::Relaxed);
                        ack_tx.notify_one();
                    });

                    // Escritor con backpressure real (single-slot último frame + ACK de requestAnimationFrame)
                    let mut last_sent_seq: u64 = 0;

                    loop {
                        if ws_closed.load(Ordering::Relaxed) {
                            break;
                        }

                        let next_frame = frames_ref.lock().ok().and_then(|g| {
                            g.as_ref()
                                .filter(|(seq, _)| *seq > last_sent_seq)
                                .map(|(seq, bytes)| (*seq, bytes.clone()))
                        });

                        let Some((seq, frame_bytes)) = next_frame else {
                            if seq_rx.changed().await.is_err() {
                                break;
                            }
                            continue;
                        };

                        if ws_tx.send(Message::Binary(frame_bytes)).await.is_err() {
                            break;
                        }
                        last_sent_seq = seq;

                        // Esperar ACK del cliente (con timeout de seguridad de 250 ms) antes de enviar el siguiente cuadro.
                        // Mientras tanto `latest_frame` se sobrescribe en sitio, descartando cuadros intermedios obsoletos.
                        let _ = tokio::time::timeout(WS_ACK_TIMEOUT, ack_notify.notified()).await;
                    }

                    reader_task.abort();
                });
            }
        });

        pipeline
    }

    pub fn endpoint_info(&self) -> VideoEndpointInfo {
        let stats = self.stats.lock().map(|s| s.clone()).unwrap_or_default();
        VideoEndpointInfo {
            ws_url: format!("ws://127.0.0.1:{}/?token={}", self.ws_port, self.token),
            token: self.token.clone(),
            stats,
        }
    }

    pub fn get_stats(&self) -> StreamStats {
        self.stats.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn get_latest_frame_bytes(&self) -> Option<Vec<u8>> {
        self.latest_frame
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|(_, bytes)| bytes.to_vec()))
    }

    pub fn stop_stream(&self) {
        if let Ok(mut guard) = self.active_handle.lock() {
            if let Some(mut handle) = guard.take() {
                handle.running.store(false, Ordering::SeqCst);
                if let Some(join) = handle.join.take() {
                    let _ = join.join();
                }
            }
        }
        if let Ok(mut stats) = self.stats.lock() {
            stats.active = false;
            stats.connected = false;
        }
    }

    pub fn start_stream(&self, host: String, port: u16, decoder_threads: u32) {
        self.stop_stream();

        let running = Arc::new(AtomicBool::new(true));
        let running_thread = running.clone();
        let latest_frame = self.latest_frame.clone();
        let frame_seq_tx = self.frame_seq_tx.clone();
        let stats_ref = self.stats.clone();

        if let Ok(mut s) = stats_ref.lock() {
            *s = StreamStats {
                active: true,
                connected: false,
                host: host.clone(),
                port,
                ..Default::default()
            };
        }

        let join = std::thread::Builder::new()
            .name("molex-h264-decoder".into())
            .spawn(move || {
                run_stream_loop(
                    host,
                    port,
                    decoder_threads,
                    running_thread,
                    latest_frame,
                    frame_seq_tx,
                    stats_ref,
                );
            })
            .ok();

        if let Ok(mut guard) = self.active_handle.lock() {
            *guard = Some(ActiveStreamHandle { running, join });
        }
    }
}

#[derive(Debug)]
struct MolexSelfSignedCertVerifier {
    algorithms: WebPkiSupportedAlgorithms,
}

impl MolexSelfSignedCertVerifier {
    fn new() -> Self {
        Self {
            algorithms: rustls::crypto::ring::default_provider().signature_verification_algorithms,
        }
    }
}

impl ServerCertVerifier for MolexSelfSignedCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

enum VideoReader {
    Tls(rustls::StreamOwned<ClientConnection, TcpStream>),
    Plain(TcpStream),
}

impl VideoReader {
    fn is_encrypted(&self) -> bool {
        matches!(self, VideoReader::Tls(_))
    }
}

impl Read for VideoReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            VideoReader::Tls(tls) => tls.read(buf),
            VideoReader::Plain(tcp) => tcp.read(buf),
        }
    }
}

enum ConnectVideoError {
    ImmediateZeroBytesEof,
    Message(String),
}

fn build_tls_client_config() -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| format!("Error configurando TLS 1.3 cliente: {}", e))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(MolexSelfSignedCertVerifier::new()))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

fn connect_tcp_with_timeout(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let target = format!("{}:{}", host.trim(), port);
    let addrs: Vec<SocketAddr> = target
        .to_socket_addrs()
        .map_err(|e| format!("No se pudo resolver {}: {}", target, e))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("Sin direcciones IP para {}", target));
    }

    let mut last_err = String::new();
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                return Ok(stream);
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("No se pudo conectar a {}: {}", target, last_err))
}

fn connect_video_stream(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<VideoReader, ConnectVideoError> {
    let mut tcp =
        connect_tcp_with_timeout(host, port, timeout).map_err(ConnectVideoError::Message)?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(2)));

    let tls_cfg = build_tls_client_config().map_err(ConnectVideoError::Message)?;
    let server_name = ServerName::try_from("molex.local")
        .map_err(|e| ConnectVideoError::Message(e.to_string()))?;
    let mut conn = ClientConnection::new(tls_cfg, server_name)
        .map_err(|e| ConnectVideoError::Message(format!("Error iniciando TLS: {}", e)))?;

    let mut fallback_to_plain = false;
    while conn.is_handshaking() {
        match conn.complete_io(&mut tcp) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(ConnectVideoError::ImmediateZeroBytesEof);
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                fallback_to_plain = true;
                break;
            }
            Err(e) => {
                return Err(ConnectVideoError::Message(format!(
                    "Error en handshake TLS con {}:{}: {}",
                    host, port, e
                )));
            }
        }
    }

    if fallback_to_plain {
        drop(tcp);
        let plain =
            connect_tcp_with_timeout(host, port, timeout).map_err(ConnectVideoError::Message)?;
        return Ok(VideoReader::Plain(plain));
    }

    let _ = tcp.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = tcp.set_write_timeout(None);
    Ok(VideoReader::Tls(rustls::StreamOwned::new(conn, tcp)))
}

fn pack_yuv420p_packet(
    frame: &VideoFrame,
    seq: u64,
    decode_us: u32,
    pts_ms: u32,
) -> Vec<u8> {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let chroma_w = width.div_ceil(2);
    let chroma_h = height.div_ceil(2);

    let y_len = width * height;
    let u_len = chroma_w * chroma_h;
    let v_len = chroma_w * chroma_h;
    let header_len = 24;

    let mut out = Vec::with_capacity(header_len + y_len + u_len + v_len);
    out.extend_from_slice(b"MOLX");
    out.extend_from_slice(&(width as u32).to_le_bytes());
    out.extend_from_slice(&(height as u32).to_le_bytes());
    out.extend_from_slice(&(seq as u32).to_le_bytes());
    out.extend_from_slice(&decode_us.to_le_bytes());
    out.extend_from_slice(&pts_ms.to_le_bytes());

    let y_stride = frame.stride(0);
    let y_data = frame.data(0);
    for row in 0..height {
        let start = row * y_stride;
        out.extend_from_slice(&y_data[start..start + width]);
    }

    let u_stride = frame.stride(1);
    let u_data = frame.data(1);
    for row in 0..chroma_h {
        let start = row * u_stride;
        out.extend_from_slice(&u_data[start..start + chroma_w]);
    }

    let v_stride = frame.stride(2);
    let v_data = frame.data(2);
    for row in 0..chroma_h {
        let start = row * v_stride;
        out.extend_from_slice(&v_data[start..start + chroma_w]);
    }

    out
}

#[derive(Debug)]
enum StreamSessionError {
    ImmediateZeroBytesEof,
    Other { message: String, received_bytes: usize },
}

fn run_stream_loop(
    host: String,
    port: u16,
    decoder_threads: u32,
    running: Arc<AtomicBool>,
    latest_frame: LatestFrameSlot,
    frame_seq_tx: watch::Sender<u64>,
    stats_ref: Arc<Mutex<StreamStats>>,
) {
    run_stream_loop_with_delay(
        host,
        port,
        decoder_threads,
        running,
        latest_frame,
        frame_seq_tx,
        stats_ref,
        Duration::from_millis(1200),
    );
}

fn run_stream_loop_with_delay(
    host: String,
    port: u16,
    decoder_threads: u32,
    running: Arc<AtomicBool>,
    latest_frame: LatestFrameSlot,
    frame_seq_tx: watch::Sender<u64>,
    stats_ref: Arc<Mutex<StreamStats>>,
    retry_delay: Duration,
) {
    const MAX_ZERO_BYTE_FAILURES: u32 = 3;
    let mut zero_byte_failures: u32 = 0;

    while running.load(Ordering::Relaxed) {
        let session_result = match connect_video_stream(&host, port, Duration::from_secs(4)) {
            Ok(mut reader) => {
                let encrypted = reader.is_encrypted();
                if let Ok(mut s) = stats_ref.lock() {
                    s.connected = true;
                    s.encrypted = encrypted;
                    s.error = None;
                }
                decode_tcp_h264_session(
                    &mut reader,
                    decoder_threads,
                    &running,
                    &latest_frame,
                    &frame_seq_tx,
                    &stats_ref,
                )
            }
            Err(ConnectVideoError::ImmediateZeroBytesEof) => {
                Err(StreamSessionError::ImmediateZeroBytesEof)
            }
            Err(ConnectVideoError::Message(err)) => {
                if let Ok(mut s) = stats_ref.lock() {
                    s.connected = false;
                    s.encrypted = false;
                    s.error = Some(err);
                }
                Ok(())
            }
        };

        match session_result {
            Ok(()) => {
                if stats_ref.lock().map(|s| s.connected).unwrap_or(false) {
                    zero_byte_failures = 0;
                }
            }
            Err(StreamSessionError::ImmediateZeroBytesEof) => {
                zero_byte_failures += 1;
                if zero_byte_failures >= MAX_ZERO_BYTE_FAILURES {
                    if let Ok(mut s) = stats_ref.lock() {
                        s.active = false;
                        s.connected = false;
                        s.encrypted = false;
                        s.error = Some(
                            "El servidor cerró el stream con 0 bytes (posible fallo de codificador VA-API/NVENC en el host)"
                                .to_string(),
                        );
                    }
                    break;
                }
                if running.load(Ordering::Relaxed) {
                    if let Ok(mut s) = stats_ref.lock() {
                        s.connected = false;
                        s.encrypted = false;
                        s.error = Some(format!(
                            "El servidor cerró el stream con 0 bytes (intento {}/{})",
                            zero_byte_failures, MAX_ZERO_BYTE_FAILURES
                        ));
                    }
                }
            }
            Err(StreamSessionError::Other {
                message,
                received_bytes,
            }) => {
                if received_bytes > 0 {
                    zero_byte_failures = 0;
                }
                if running.load(Ordering::Relaxed) {
                    if let Ok(mut s) = stats_ref.lock() {
                        s.connected = false;
                        s.encrypted = false;
                        s.error = Some(message);
                    }
                }
            }
        }

        let step = Duration::from_millis(50);
        let mut waited = Duration::ZERO;
        while waited < retry_delay {
            if !running.load(Ordering::Relaxed) {
                return;
            }
            let chunk = (retry_delay - waited).min(step);
            std::thread::sleep(chunk);
            waited += chunk;
        }
    }
}

fn decode_tcp_h264_session<R: Read>(
    tcp: &mut R,
    decoder_threads: u32,
    running: &AtomicBool,
    latest_frame: &LatestFrameSlot,
    frame_seq_tx: &watch::Sender<u64>,
    stats_ref: &Arc<Mutex<StreamStats>>,
) -> Result<(), StreamSessionError> {
    let mut opened = open_h264_decoder(decoder_threads, true)
        .or_else(|_| open_h264_decoder(decoder_threads, false))
        .map_err(|message| StreamSessionError::Other {
            message,
            received_bytes: 0,
        })?;

    if let Ok(mut s) = stats_ref.lock() {
        s.hw_accel = if opened.vaapi_enabled {
            "VA-API".to_string()
        } else {
            "CPU".to_string()
        };
    }

    let parser = ParserGuard::new_h264().map_err(|message| StreamSessionError::Other {
        message,
        received_bytes: 0,
    })?;
    let mut decoded_frame = VideoFrame::empty();
    let mut sw_frame = VideoFrame::empty();
    let mut yuv_frame = VideoFrame::empty();
    let mut scaler: Option<(ScalerContext, u32, u32, Pixel)> = None;

    let mut read_buf = vec![0u8; 128 * 1024];
    let mut seq = 0u64;
    let stream_start = Instant::now();
    let mut fps_window_start = Instant::now();
    let mut fps_frames = 0u32;
    let mut bytes_window = 0usize;
    let mut total_bytes_read = 0usize;
    let mut vaapi_init_errors = 0u32;

    while running.load(Ordering::Relaxed) {
        let n = match tcp.read(&mut read_buf) {
            Ok(0) => {
                if total_bytes_read == 0 {
                    return Err(StreamSessionError::ImmediateZeroBytesEof);
                }
                return Err(StreamSessionError::Other {
                    message: "El servidor cerró el stream de video".into(),
                    received_bytes: total_bytes_read,
                });
            }
            Ok(n) => n,
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => {
                return Err(StreamSessionError::Other {
                    message: format!("Error leyendo stream H.264: {}", e),
                    received_bytes: total_bytes_read,
                });
            }
        };

        total_bytes_read += n;
        bytes_window += n;
        let mut offset = 0usize;

        while offset < n && running.load(Ordering::Relaxed) {
            let mut out_data: *mut u8 = std::ptr::null_mut();
            let mut out_size: i32 = 0;

            let consumed = unsafe {
                ffi::av_parser_parse2(
                    parser.ptr,
                    opened.decoder.as_mut_ptr(),
                    &mut out_data,
                    &mut out_size,
                    read_buf[offset..n].as_ptr(),
                    (n - offset) as i32,
                    ffi::AV_NOPTS_VALUE,
                    ffi::AV_NOPTS_VALUE,
                    0,
                )
            };

            if consumed < 0 {
                return Err(StreamSessionError::Other {
                    message: "Error interno en av_parser_parse2".into(),
                    received_bytes: total_bytes_read,
                });
            }
            offset += consumed as usize;

            if out_size > 0 && !out_data.is_null() {
                let pkt_bytes =
                    unsafe { std::slice::from_raw_parts(out_data, out_size as usize) };
                let pkt = ffmpeg_next::Packet::copy(pkt_bytes);
                let decode_started = Instant::now();

                match opened.decoder.send_packet(&pkt) {
                    Ok(()) => {
                        while opened.decoder.receive_frame(&mut decoded_frame).is_ok() {
                            let is_hw_vaapi = decoded_frame.format() == Pixel::VAAPI;
                            let source_frame: &VideoFrame = if is_hw_vaapi {
                                let transfer_ok = unsafe {
                                    ffi::av_frame_unref(sw_frame.as_mut_ptr());
                                    ffi::av_hwframe_transfer_data(
                                        sw_frame.as_mut_ptr(),
                                        decoded_frame.as_ptr(),
                                        0,
                                    ) >= 0
                                };
                                if !transfer_ok {
                                    if opened.vaapi_enabled && seq == 0 {
                                        if let Ok(cpu_dec) =
                                            open_h264_decoder(decoder_threads, false)
                                        {
                                            opened = cpu_dec;
                                            if let Ok(mut s) = stats_ref.lock() {
                                                s.hw_accel = "CPU".to_string();
                                            }
                                        }
                                    }
                                    continue;
                                }
                                &sw_frame
                            } else {
                                &decoded_frame
                            };

                            let w = source_frame.width();
                            let h = source_frame.height();
                            let fmt = source_frame.format();
                            if w == 0 || h == 0 {
                                continue;
                            }

                            let frame_to_pack: &VideoFrame = if fmt == Pixel::YUV420P {
                                source_frame
                            } else {
                                let needs_new_scaler = match &scaler {
                                    Some((_, sw, sh, sfmt)) => {
                                        *sw != w || *sh != h || *sfmt != fmt
                                    }
                                    None => true,
                                };
                                if needs_new_scaler {
                                    let sc = ScalerContext::get(
                                        fmt,
                                        w,
                                        h,
                                        Pixel::YUV420P,
                                        w,
                                        h,
                                        ScalerFlags::FAST_BILINEAR,
                                    )
                                    .map_err(|e| {
                                        StreamSessionError::Other {
                                            message: format!("Error creando sws_scale: {}", e),
                                            received_bytes: total_bytes_read,
                                        }
                                    })?;
                                    scaler = Some((sc, w, h, fmt));
                                }
                                if let Some((ref mut sc, _, _, _)) = scaler {
                                    sc.run(source_frame, &mut yuv_frame).map_err(|e| {
                                        StreamSessionError::Other {
                                            message: format!(
                                                "Error convirtiendo pixel format: {}",
                                                e
                                            ),
                                            received_bytes: total_bytes_read,
                                        }
                                    })?;
                                }
                                &yuv_frame
                            };

                            seq += 1;
                            fps_frames += 1;
                            let decode_us = decode_started.elapsed().as_micros() as u32;
                            let pts_ms = stream_start.elapsed().as_millis() as u32;

                            // Bytes refcounted zero-copy para el servidor WebSocket
                            let packed = Bytes::from(pack_yuv420p_packet(
                                frame_to_pack,
                                seq,
                                decode_us,
                                pts_ms,
                            ));

                            if let Ok(mut guard) = latest_frame.lock() {
                                *guard = Some((seq, packed));
                            }
                            let _ = frame_seq_tx.send(seq);

                            let elapsed_win = fps_window_start.elapsed().as_secs_f32();
                            if elapsed_win >= 0.5 || seq == 1 {
                                let fps = if elapsed_win > 0.05 {
                                    (fps_frames as f32) / elapsed_win
                                } else {
                                    0.0
                                };
                                let kbps = if elapsed_win > 0.05 {
                                    ((bytes_window as f32 * 8.0) / elapsed_win / 1000.0) as u32
                                } else {
                                    0
                                };
                                if let Ok(mut s) = stats_ref.lock() {
                                    s.connected = true;
                                    s.hw_accel = if is_hw_vaapi {
                                        "VA-API".to_string()
                                    } else {
                                        "CPU".to_string()
                                    };
                                    s.width = w;
                                    s.height = h;
                                    s.fps = (fps * 10.0).round() / 10.0;
                                    s.decode_ms = (decode_us as f32 / 100.0).round() / 10.0;
                                    s.kbps = kbps;
                                    s.frame_seq = seq;
                                    s.error = None;
                                }
                                if elapsed_win >= 0.5 {
                                    fps_window_start = Instant::now();
                                    fps_frames = 0;
                                    bytes_window = 0;
                                }
                            }
                        }
                    }
                    Err(_) => {
                        // Si VA-API falla en los primeros paquetes (perfil o driver incompatible), caer a CPU limpio
                        if opened.vaapi_enabled && seq == 0 {
                            vaapi_init_errors += 1;
                            if vaapi_init_errors >= 3 {
                                if let Ok(cpu_dec) = open_h264_decoder(decoder_threads, false) {
                                    opened = cpu_dec;
                                    if let Ok(mut s) = stats_ref.lock() {
                                        s.hw_accel = "CPU".to_string();
                                    }
                                    let _ = opened.decoder.send_packet(&pkt);
                                }
                            }
                        }
                    }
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
    fn reserves_cpu_headroom_on_two_core_laptops() {
        assert_eq!(compute_decoder_threads(4, 2, false), 1);
        assert_eq!(compute_decoder_threads(4, 1, false), 1);
        assert_eq!(compute_decoder_threads(4, 8, false), 4);
        assert_eq!(compute_decoder_threads(16, 4, false), 3);
        assert_eq!(compute_decoder_threads(4, 8, true), 1);
    }

    #[test]
    fn packs_yuv420p_packet_with_molx_header() {
        let mut frame = VideoFrame::new(Pixel::YUV420P, 4, 2);
        frame.data_mut(0)[..4].copy_from_slice(&[10, 20, 30, 40]);
        let y_stride = frame.stride(0);
        frame.data_mut(0)[y_stride..y_stride + 4].copy_from_slice(&[50, 60, 70, 80]);
        frame.data_mut(1)[..2].copy_from_slice(&[128, 129]);
        frame.data_mut(2)[..2].copy_from_slice(&[200, 201]);

        let packet = pack_yuv420p_packet(&frame, 7, 450, 1234);
        assert_eq!(&packet[0..4], b"MOLX");
        assert_eq!(u32::from_le_bytes(packet[4..8].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(packet[8..12].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(packet[12..16].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(packet[16..20].try_into().unwrap()), 450);
        assert_eq!(u32::from_le_bytes(packet[20..24].try_into().unwrap()), 1234);
        assert_eq!(packet.len(), 24 + 8 + 2 + 2);
        assert_eq!(&packet[24..32], &[10, 20, 30, 40, 50, 60, 70, 80]);
        assert_eq!(&packet[32..34], &[128, 129]);
        assert_eq!(&packet[34..36], &[200, 201]);
    }

    #[test]
    fn decodes_real_h264_annex_b_stream_over_tcp() {
        use std::io::Write;
        FFMPEG_INIT.call_once(|| {
            let _ = ffmpeg_next::init();
        });

        const H264_SAMPLE: &[u8] = &[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x04, 0x26, 0xc0, 0x44, 0x00,
            0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xc8, 0x3c, 0x48, 0x99, 0x20, 0x00,
            0x00, 0x00, 0x01, 0x68, 0xcb, 0x83, 0xcb, 0x20, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84,
            0x0b, 0xf1, 0x18, 0xa0, 0x00, 0x24, 0x73, 0x1c, 0x00, 0x04, 0x43, 0x63, 0x80, 0x00,
            0x9a, 0xd4, 0x9c, 0x9c, 0x9d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5e,
            0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x38, 0x15, 0xe1, 0x18, 0x00, 0x00, 0x00, 0x01,
        ];

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_thread = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let _ = conn.write_all(H264_SAMPLE);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(120));
        });

        let mut tcp = connect_tcp_with_timeout("127.0.0.1", port, Duration::from_secs(2)).unwrap();
        let running = AtomicBool::new(true);
        let latest_frame: LatestFrameSlot = Arc::new(Mutex::new(None));
        let (seq_tx, _seq_rx) = watch::channel(0u64);
        let stats = Arc::new(Mutex::new(StreamStats::default()));

        let _ = decode_tcp_h264_session(&mut tcp, 2, &running, &latest_frame, &seq_tx, &stats);
        let _ = server_thread.join();

        let (_, packet) = latest_frame
            .lock()
            .unwrap()
            .clone()
            .expect("Debe haber decodificado al menos un frame H.264 64x64");
        assert_eq!(&packet[0..4], b"MOLX");
        assert_eq!(u32::from_le_bytes(packet[4..8].try_into().unwrap()), 64);
        assert_eq!(u32::from_le_bytes(packet[8..12].try_into().unwrap()), 64);
        assert_eq!(packet.len(), 24 + 64 * 64 + 32 * 32 + 32 * 32);
    }

    #[test]
    fn stops_retrying_after_three_immediate_zero_byte_eofs() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                if let Ok((conn, _)) = listener.accept() {
                    drop(conn);
                }
            }
        });

        let running = Arc::new(AtomicBool::new(true));
        let latest_frame: LatestFrameSlot = Arc::new(Mutex::new(None));
        let (seq_tx, _seq_rx) = watch::channel(0u64);
        let stats = Arc::new(Mutex::new(StreamStats {
            active: true,
            ..Default::default()
        }));

        run_stream_loop_with_delay(
            "127.0.0.1".to_string(),
            port,
            2,
            running.clone(),
            latest_frame,
            seq_tx,
            stats.clone(),
            Duration::from_millis(20),
        );
        let _ = server.join();

        let final_stats = stats.lock().unwrap().clone();
        assert!(!final_stats.active);
        assert!(!final_stats.connected);
        assert_eq!(
            final_stats.error.as_deref(),
            Some("El servidor cerró el stream con 0 bytes (posible fallo de codificador VA-API/NVENC en el host)")
        );
    }
}
