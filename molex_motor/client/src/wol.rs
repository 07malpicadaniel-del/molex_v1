use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::process::Command as StdCommand;
use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinSet;

use crate::models::{DeviceProfile, MolexError, WakeProgress, WakeResult, WakeStage};
use crate::ssh_video::{get_rt, MolexVideoClient};
use crate::tunnel::get_tailscale_status_async;

/// Parsea una dirección MAC en formato `XX:XX:XX:XX:XX:XX`, `XX-XX-XX-XX-XX-XX` o `XXXXXXXXXXXX`.
pub fn parse_mac_address(mac: &str) -> Result<[u8; 6], MolexError> {
    let cleaned: String = mac
        .trim()
        .chars()
        .filter(|c| *c != ':' && *c != '-' && *c != '.')
        .collect();

    if cleaned.len() != 12 {
        return Err(MolexError::Generic(format!(
            "Dirección MAC inválida '{}': se esperan 6 octetos hexadecimales (XX:XX:XX:XX:XX:XX)",
            mac
        )));
    }

    let mut bytes = [0u8; 6];
    for i in 0..6 {
        let slice = &cleaned[i * 2..i * 2 + 2];
        bytes[i] = u8::from_str_radix(slice, 16).map_err(|_| {
            MolexError::Generic(format!("Octeto hexadecimal inválido '{}' en MAC '{}'", slice, mac))
        })?;
    }

    Ok(bytes)
}

/// Construye la trama mágica estándar Wake-on-LAN de 102 bytes (`6x 0xFF` + `16x MAC`).
pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0u8; 102];
    packet[..6].fill(0xFF);
    for i in 0..16 {
        let start = 6 + i * 6;
        packet[start..start + 6].copy_from_slice(&mac);
    }
    packet
}

/// Comprueba si una IPv4 pertenece al rango CGNAT de Tailscale (`100.64.0.0/10`).
pub fn is_tailscale_cgnat_ip(ip: Ipv4Addr) -> bool {
    (u32::from(ip) & 0xFFC0_0000) == 0x6440_0000
}

fn is_private_lan_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_private() && !is_tailscale_cgnat_ip(ip)
}

fn derive_slash24_broadcast(ip: Ipv4Addr) -> Ipv4Addr {
    let [a, b, c, _] = ip.octets();
    Ipv4Addr::new(a, b, c, 255)
}

/// Parsea `ip -4 -o addr show scope global` para descubrir pares `(ip_local, broadcast_subred)`
/// de interfaces LAN reales (excluyendo Tailscale, Docker y puentes virtuales).
pub fn parse_ip_addr_broadcasts(raw: &str) -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 {
            continue;
        }
        let iface = parts[1];
        if iface == "lo"
            || iface.starts_with("tailscale")
            || iface.starts_with("docker")
            || iface.starts_with("br-")
            || iface.starts_with("veth")
            || iface.starts_with("virbr")
            || iface.starts_with("wg")
        {
            continue;
        }
        let Some(inet_pos) = parts.iter().position(|&p| p == "inet") else {
            continue;
        };
        let Some(cidr) = parts.get(inet_pos + 1) else {
            continue;
        };
        let Some((ip_str, prefix_str)) = cidr.split_once('/') else {
            continue;
        };
        let Ok(local_ip) = ip_str.parse::<Ipv4Addr>() else {
            continue;
        };
        if !is_private_lan_ipv4(local_ip) {
            continue;
        }
        let bcast = parts
            .iter()
            .position(|&p| p == "brd")
            .and_then(|idx| parts.get(idx + 1))
            .and_then(|s| s.parse::<Ipv4Addr>().ok())
            .unwrap_or_else(|| {
                let prefix: u32 = prefix_str.parse().unwrap_or(24).min(32);
                if prefix == 0 {
                    Ipv4Addr::BROADCAST
                } else {
                    let mask = !0u32 << (32 - prefix);
                    Ipv4Addr::from(u32::from(local_ip) | !mask)
                }
            });

        if !out.iter().any(|&(ip, brd)| ip == local_ip && brd == bcast) {
            out.push((local_ip, bcast));
        }
    }
    out
}

fn discover_local_lan_targets(
    configured_broadcast: &str,
    target_lan_host: Option<&str>,
) -> Vec<(Option<Ipv4Addr>, Ipv4Addr)> {
    let mut targets: Vec<(Option<Ipv4Addr>, Ipv4Addr)> = Vec::new();
    let mut push_unique = |bind_ip: Option<Ipv4Addr>, bcast: Ipv4Addr| {
        if !targets.iter().any(|&(b, dst)| b == bind_ip && dst == bcast) {
            targets.push((bind_ip, bcast));
        }
    };

    // 1. Interfaces LAN físicas/Wi-Fi locales (evitando que Linux envíe por tailscale0 o docker0)
    if let Ok(output) = StdCommand::new("ip")
        .args(["-4", "-o", "addr", "show", "scope", "global"])
        .output()
    {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            for (local_ip, brd) in parse_ip_addr_broadcasts(&text) {
                push_unique(Some(local_ip), brd);
                push_unique(Some(local_ip), Ipv4Addr::BROADCAST);
            }
        }
    }

    // 2. Broadcast /24 derivado de la IP LAN del equipo destino
    if let Some(host_str) = target_lan_host {
        if let Ok(dest_ip) = host_str.trim().parse::<Ipv4Addr>() {
            if is_private_lan_ipv4(dest_ip) {
                let subnet_bcast = derive_slash24_broadcast(dest_ip);
                let bound_src = UdpSocket::bind("0.0.0.0:0")
                    .ok()
                    .and_then(|s| s.connect((dest_ip, 9)).ok().and_then(|_| s.local_addr().ok()))
                    .and_then(|a| match a.ip() {
                        IpAddr::V4(v4) if is_private_lan_ipv4(v4) => Some(v4),
                        _ => None,
                    });
                push_unique(bound_src, subnet_bcast);
            }
        }
    }

    // 3. Broadcast configurado explícitamente por el usuario + fallback 255.255.255.255
    let cfg = configured_broadcast.trim();
    if let Ok(cfg_ip) = cfg.parse::<Ipv4Addr>() {
        push_unique(None, cfg_ip);
    }
    push_unique(None, Ipv4Addr::BROADCAST);

    targets
}

/// Envía el Magic Packet Wake-on-LAN por UDP al puerto `9` (y `7`) usando broadcast.
pub fn send_magic_packet(mac: &str, broadcast_ip: &str) -> Result<(), MolexError> {
    send_magic_packet_multi(mac, broadcast_ip, None)
}

/// Envía una ráfaga de 3 tramas Magic Packet sobre los puertos `9` y `7` a través de
/// todas las interfaces LAN locales válidas y el broadcast configurado para evitar pérdidas en Wi-Fi 2.4 GHz.
pub fn send_magic_packet_multi(
    mac: &str,
    broadcast_ip: &str,
    target_lan_host: Option<&str>,
) -> Result<(), MolexError> {
    let mac_bytes = parse_mac_address(mac)?;
    let packet = build_magic_packet(mac_bytes);
    let targets = discover_local_lan_targets(broadcast_ip, target_lan_host);

    let mut sent_any = false;
    let mut last_err: Option<String> = None;

    for burst in 0..3 {
        for &(bind_ip, bcast_ip) in &targets {
            let bind_addr = SocketAddr::from((bind_ip.unwrap_or(Ipv4Addr::UNSPECIFIED), 0));
            let Ok(socket) = UdpSocket::bind(bind_addr) else {
                continue;
            };
            if socket.set_broadcast(true).is_err() {
                continue;
            }
            for port in [9u16, 7u16] {
                match socket.send_to(&packet, SocketAddr::from((bcast_ip, port))) {
                    Ok(_) => sent_any = true,
                    Err(e) => last_err = Some(format!("{}:{}: {}", bcast_ip, port, e)),
                }
            }
        }
        if burst < 2 {
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    if !sent_any {
        return Err(MolexError::Generic(format!(
            "Error enviando Magic Packet WoL: {}",
            last_err.unwrap_or_else(|| "Sin interfaz de red disponible".into())
        )));
    }

    Ok(())
}

/// Estima si el cliente actual está fuera de la LAN local del equipo destino.
pub fn is_outside_local_lan(profile: &DeviceProfile) -> bool {
    let target = profile.preferred_host();
    if let Ok(IpAddr::V4(dest_ip)) = target.parse::<IpAddr>() {
        if is_tailscale_cgnat_ip(dest_ip) {
            return true;
        }
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect((dest_ip, 9)).is_ok() {
                if let Ok(local_addr) = sock.local_addr() {
                    if let IpAddr::V4(src_ip) = local_addr.ip() {
                        if is_tailscale_cgnat_ip(src_ip) {
                            return true;
                        }
                        let same_slash24 = src_ip.octets()[..3] == dest_ip.octets()[..3];
                        return !same_slash24;
                    }
                }
            }
        }
    }

    target.starts_with("100.")
}

/// Parsea una especificación de relay (`100.x.y.z`, `usuario@100.x.y.z`, `usuario@host:2222`).
pub fn parse_relay_spec(spec: &str, default_user: &str, default_port: u16) -> DeviceProfile {
    let trimmed = spec.trim();
    let (user, host_port) = match trimmed.split_once('@') {
        Some((u, hp)) if !u.trim().is_empty() => (u.trim().to_string(), hp.trim()),
        _ => (default_user.trim().to_string(), trimmed),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => {
            (h.trim().to_string(), p.parse::<u16>().unwrap_or(default_port))
        }
        _ => (host_port.to_string(), default_port),
    };

    DeviceProfile {
        id: format!("relay-{}", host),
        name: format!("WoL Relay ({})", host),
        host,
        ssh_port: if port == 0 { 22 } else { port },
        username: if user.is_empty() {
            "root".to_string()
        } else {
            user
        },
        ..Default::default()
    }
}

/// Construye un comando ligero (wakeonlan / python3 / perl) validando estrictamente MAC y broadcast IP.
pub fn build_relay_wol_command(mac: &str, broadcast_ip: &str) -> Result<String, MolexError> {
    let mac_bytes = parse_mac_address(mac)?;
    let mac_colon = format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac_bytes[0], mac_bytes[1], mac_bytes[2], mac_bytes[3], mac_bytes[4], mac_bytes[5]
    );
    let mac_hex12 = format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        mac_bytes[0], mac_bytes[1], mac_bytes[2], mac_bytes[3], mac_bytes[4], mac_bytes[5]
    );

    let bcast_trimmed = broadcast_ip.trim();
    let bcast_ip: Ipv4Addr = if bcast_trimmed.is_empty() {
        Ipv4Addr::BROADCAST
    } else {
        bcast_trimmed.parse::<Ipv4Addr>().map_err(|_| {
            MolexError::Generic(format!(
                "IP de broadcast inválida '{}' para WoL relay",
                broadcast_ip
            ))
        })?
    };
    let bcast_str = bcast_ip.to_string();

    Ok(format!(
        "if command -v wakeonlan >/dev/null 2>&1; then \
           wakeonlan -i {bcast} {mac_colon}; \
         elif command -v python3 >/dev/null 2>&1; then \
           python3 -c 'import socket; m=bytes.fromhex(\"{hex12}\"); s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM); s.setsockopt(socket.SOL_SOCKET,socket.SO_BROADCAST,1); s.sendto(b\"\\xff\"*6+m*16,(\"{bcast}\",9))'; \
         elif command -v perl >/dev/null 2>&1; then \
           perl -e 'use Socket; socket(S,PF_INET,SOCK_DGRAM,getprotobyname(\"udp\")); setsockopt(S,SOL_SOCKET,SO_BROADCAST,1); send(S,\"\\xff\"x6 . pack(\"H12\",\"{hex12}\")x16,0,pack_sockaddr_in(9,inet_aton(\"{bcast}\")));'; \
         else \
           echo \"NO_WOL_TOOL\" >&2; exit 127; \
         fi",
        bcast = bcast_str,
        mac_colon = mac_colon,
        hex12 = mac_hex12
    ))
}

/// Envía el Magic Packet ejecutando el comando por SSH en un nodo relay dentro de la LAN destino.
pub async fn send_magic_packet_via_relay_async(
    profile: &DeviceProfile,
    relay_spec: &str,
    mac: &str,
    broadcast_ip: &str,
) -> Result<(), MolexError> {
    let relay_cmd = build_relay_wol_command(mac, broadcast_ip)?;
    let mut relay_profile = parse_relay_spec(relay_spec, &profile.username, profile.ssh_port);
    relay_profile.password = profile.password.clone();

    let client = MolexVideoClient::from_device(relay_profile);
    client.connect_async().await.map_err(|e| {
        MolexError::Generic(format!("Error conectando al relay WoL '{}': {}", relay_spec, e))
    })?;

    let exec_res = client.execute_command_async(relay_cmd).await;
    client.disconnect_async().await;

    let out = exec_res?;
    if out.exit_code != Some(0) {
        return Err(MolexError::Generic(format!(
            "El nodo relay '{}' no pudo enviar el Magic Packet: {}",
            relay_spec, out.output
        )));
    }
    Ok(())
}

async fn probe_tcp_port(host: &str, port: u16, timeout_ms: u64) -> bool {
    let addr = format!("{}:{}", host, port);
    matches!(
        tokio::time::timeout(Duration::from_millis(timeout_ms), TcpStream::connect(&addr)).await,
        Ok(Ok(_))
    )
}

fn emit_progress(tx: &Option<UnboundedSender<WakeProgress>>, progress: WakeProgress) {
    if let Some(sender) = tx {
        let _ = sender.send(progress);
    }
}

/// Valida MAC/host y envía la ráfaga inicial Magic Packet (local multi-interfaz o vía relay SSH).
/// Devuelve el perfil saneado, el mensaje inicial y si se usó relay inmediatamente.
pub async fn send_initial_wol_async(
    profile: &DeviceProfile,
) -> Result<(DeviceProfile, String, bool), MolexError> {
    let clean = profile.sanitized();
    let mac = clean.mac_address.as_deref().ok_or_else(|| {
        MolexError::Generic(
            "El dispositivo no tiene dirección MAC configurada para Wake-on-LAN".into(),
        )
    })?;
    // Validar sintaxis MAC antes de despachar
    let _ = parse_mac_address(mac)?;

    if clean.candidate_hosts().is_empty() {
        return Err(MolexError::Generic(
            "El dispositivo no tiene host ni tailscale_ip configurado".into(),
        ));
    }

    let broadcast_ip = clean.effective_broadcast_ip().to_string();
    let relay_host = clean.wol_relay_host.clone();
    let use_relay_immediately = relay_host.is_some() && is_outside_local_lan(&clean);

    let sent_msg = if let Some(ref relay) = relay_host {
        if use_relay_immediately {
            send_magic_packet_via_relay_async(&clean, relay, mac, &broadcast_ip).await?;
            format!("Enviando Magic Packet WoL vía relay {}...", relay)
        } else {
            let mac_owned = mac.to_string();
            let bcast_owned = broadcast_ip.clone();
            let host_owned = clean.host.clone();
            tokio::task::spawn_blocking(move || {
                send_magic_packet_multi(&mac_owned, &bcast_owned, Some(&host_owned))
            })
            .await
            .map_err(|e| MolexError::Generic(e.to_string()))??;
            "Enviando Magic Packet WoL (LAN + broadcast)...".to_string()
        }
    } else {
        let mac_owned = mac.to_string();
        let bcast_owned = broadcast_ip.clone();
        let host_owned = clean.host.clone();
        tokio::task::spawn_blocking(move || {
            send_magic_packet_multi(&mac_owned, &bcast_owned, Some(&host_owned))
        })
        .await
        .map_err(|e| MolexError::Generic(e.to_string()))??;
        "Enviando Magic Packet WoL (LAN + broadcast)...".to_string()
    };

    Ok((clean, sent_msg, use_relay_immediately))
}

/// Espera en paralelo (cada 2 s reales, máximo 60 s) a que el equipo despierte en LAN o Tailscale.
pub async fn wait_for_wake_async(
    clean: DeviceProfile,
    sent_msg: String,
    use_relay_immediately: bool,
    progress_tx: Option<UnboundedSender<WakeProgress>>,
) -> Result<WakeResult, MolexError> {
    let mac = clean.mac_address.clone().unwrap_or_default();
    let broadcast_ip = clean.effective_broadcast_ip().to_string();
    let relay_host = clean.wol_relay_host.clone();
    let candidates = clean.candidate_hosts();

    let started = Instant::now();
    let max_attempts: u32 = 30; // 60 segundos exactos (ciclo regulado de 2 s)

    emit_progress(
        &progress_tx,
        WakeProgress {
            device_id: clean.id.clone(),
            stage: WakeStage::PacketSent,
            attempt: 0,
            max_attempts,
            tailscale_online: false,
            ssh_ready: false,
            video_ready: false,
            resolved_host: None,
            message: sent_msg,
        },
    );

    let mut ssh_only_grace_polls: u32 = 0;

    for attempt in 1..=max_attempts {
        let tick_start = Instant::now();

        // Reintentos automáticos del Magic Packet en los primeros segundos para compensar pérdida UDP/Wi-Fi
        if attempt == 2 {
            if let Some(ref relay) = relay_host {
                if !use_relay_immediately {
                    let _ =
                        send_magic_packet_via_relay_async(&clean, relay, &mac, &broadcast_ip).await;
                }
            }
            let mac_c = mac.clone();
            let bcast_c = broadcast_ip.clone();
            let host_c = clean.host.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = send_magic_packet_multi(&mac_c, &bcast_c, Some(&host_c));
            })
            .await;
        } else if attempt == 4 {
            let mac_c = mac.clone();
            let bcast_c = broadcast_ip.clone();
            let host_c = clean.host.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = send_magic_packet_multi(&mac_c, &bcast_c, Some(&host_c));
            })
            .await;
        }

        // Consultar Tailscale (timeout acotado 1.2s) sin bloquear el ciclo
        let mut tailscale_online = false;
        let mut ts_resolved_ip: Option<String> = None;

        if let Ok(Ok(ts_status)) =
            tokio::time::timeout(Duration::from_millis(1200), get_tailscale_status_async()).await
        {
            if ts_status.is_running {
                for peer in &ts_status.peers {
                    let matches_ip = clean
                        .tailscale_ip
                        .as_deref()
                        .map(|ip| peer.tailscale_ips.iter().any(|p| p == ip))
                        .unwrap_or(false);
                    let matches_host = peer.tailscale_ips.iter().any(|p| p == &clean.host)
                        || (!clean.name.is_empty()
                            && peer.hostname.eq_ignore_ascii_case(&clean.name));

                    if (matches_ip || matches_host) && peer.online {
                        tailscale_online = true;
                        ts_resolved_ip = peer.primary_ip.clone();
                        break;
                    }
                }
            }
        }

        // Sondeo concurrente de todos los hosts candidatos (priorizando LAN si ambos responden)
        let mut probe_hosts: Vec<String> = Vec::new();
        for c in &candidates {
            if !c.starts_with("100.") && !probe_hosts.iter().any(|h| h == c) {
                probe_hosts.push(c.clone());
            }
        }
        if tailscale_online {
            if let Some(ref ts_ip) = ts_resolved_ip {
                if !probe_hosts.iter().any(|h| h == ts_ip) {
                    probe_hosts.push(ts_ip.clone());
                }
            }
        }
        for c in &candidates {
            if !probe_hosts.iter().any(|h| h == c) {
                probe_hosts.push(c.clone());
            }
        }

        let mut probes = JoinSet::new();
        for (idx, host) in probe_hosts.iter().cloned().enumerate() {
            let vport = clean.video_port;
            let sport = clean.ssh_port;
            probes.spawn(async move {
                let (vid_ok, ssh_ok) = tokio::join!(
                    probe_tcp_port(&host, vport, 800),
                    probe_tcp_port(&host, sport, 800)
                );
                (idx, host, vid_ok, ssh_ok)
            });
        }

        let mut results: Vec<(usize, String, bool, bool)> = Vec::with_capacity(probe_hosts.len());
        while let Some(joined) = probes.join_next().await {
            if let Ok(item) = joined {
                results.push(item);
            }
        }
        // Orden determinista: LAN primero (índice más bajo), luego Tailscale
        results.sort_by_key(|r| r.0);

        let ready_video_host = results.iter().find(|r| r.2).map(|r| r.1.clone());
        let ready_ssh_host = results.iter().find(|r| r.3).map(|r| r.1.clone());

        if let Some(resolved) = ready_video_host {
            let via_tailscale = resolved.starts_with("100.");
            let ssh_ready = ready_ssh_host.is_some();
            emit_progress(
                &progress_tx,
                WakeProgress {
                    device_id: clean.id.clone(),
                    stage: WakeStage::Ready,
                    attempt,
                    max_attempts,
                    tailscale_online,
                    ssh_ready,
                    video_ready: true,
                    resolved_host: Some(resolved.clone()),
                    message: "Host en línea — conectando automáticamente...".to_string(),
                },
            );
            return Ok(WakeResult {
                device_id: clean.id,
                resolved_host: resolved,
                via_tailscale,
                ssh_ready,
                video_ready: true,
                elapsed_secs: started.elapsed().as_secs(),
            });
        }

        if let Some(ref ssh_host) = ready_ssh_host {
            ssh_only_grace_polls += 1;
            if ssh_only_grace_polls >= 4 || attempt == max_attempts {
                let via_tailscale = ssh_host.starts_with("100.");
                emit_progress(
                    &progress_tx,
                    WakeProgress {
                        device_id: clean.id.clone(),
                        stage: WakeStage::Ready,
                        attempt,
                        max_attempts,
                        tailscale_online,
                        ssh_ready: true,
                        video_ready: false,
                        resolved_host: Some(ssh_host.clone()),
                        message: "Host en línea — conectando automáticamente...".to_string(),
                    },
                );
                return Ok(WakeResult {
                    device_id: clean.id,
                    resolved_host: ssh_host.clone(),
                    via_tailscale,
                    ssh_ready: true,
                    video_ready: false,
                    elapsed_secs: started.elapsed().as_secs(),
                });
            }

            emit_progress(
                &progress_tx,
                WakeProgress {
                    device_id: clean.id.clone(),
                    stage: WakeStage::VpnOnlineWaitingDaemon,
                    attempt,
                    max_attempts,
                    tailscale_online,
                    ssh_ready: true,
                    video_ready: false,
                    resolved_host: Some(ssh_host.clone()),
                    message: format!(
                        "SSH activo en {}, esperando daemon de video ({})...",
                        ssh_host, clean.video_port
                    ),
                },
            );
        } else if attempt < max_attempts {
            if tailscale_online {
                emit_progress(
                    &progress_tx,
                    WakeProgress {
                        device_id: clean.id.clone(),
                        stage: WakeStage::VpnOnlineWaitingDaemon,
                        attempt,
                        max_attempts,
                        tailscale_online: true,
                        ssh_ready: false,
                        video_ready: false,
                        resolved_host: ts_resolved_ip.clone(),
                        message: format!(
                            "Nodo activo en Tailscale, esperando servicios SSH/Video... ({}/{})",
                            attempt, max_attempts
                        ),
                    },
                );
            } else {
                emit_progress(
                    &progress_tx,
                    WakeProgress {
                        device_id: clean.id.clone(),
                        stage: WakeStage::WaitingForNetwork,
                        attempt,
                        max_attempts,
                        tailscale_online: false,
                        ssh_ready: false,
                        video_ready: false,
                        resolved_host: None,
                        message: format!(
                            "Esperando arranque del sistema y red... ({}/{})",
                            attempt, max_attempts
                        ),
                    },
                );
            }
        }

        if attempt < max_attempts {
            // Regular a 2.0 s reales por intento para que 30 intentos jamás superen ~60 s
            let elapsed = tick_start.elapsed();
            if elapsed < Duration::from_secs(2) {
                tokio::time::sleep(Duration::from_secs(2) - elapsed).await;
            }
        }
    }

    let elapsed_secs = started.elapsed().as_secs();
    let timeout_msg = format!(
        "Sin respuesta tras {}s. Verifica que el cable Ethernet tenga enlace activo, WoL (ethtool g / ErP Disabled) y la MAC correcta.",
        elapsed_secs
    );

    emit_progress(
        &progress_tx,
        WakeProgress {
            device_id: clean.id.clone(),
            stage: WakeStage::Timeout,
            attempt: max_attempts,
            max_attempts,
            tailscale_online: false,
            ssh_ready: false,
            video_ready: false,
            resolved_host: None,
            message: timeout_msg.clone(),
        },
    );

    Err(MolexError::Generic(format!(
        "El equipo '{}' no respondió tras {} segundos: {}",
        clean.name, elapsed_secs, timeout_msg
    )))
}

/// Envía el Magic Packet y realiza sondeo concurrente cada 2s sobre LAN y Tailscale.
pub async fn wake_and_wait_async(
    profile: DeviceProfile,
    progress_tx: Option<UnboundedSender<WakeProgress>>,
) -> Result<WakeResult, MolexError> {
    let (clean, sent_msg, use_relay_immediately) = send_initial_wol_async(&profile).await?;
    wait_for_wake_async(clean, sent_msg, use_relay_immediately, progress_tx).await
}

pub fn wake_and_wait(profile: DeviceProfile) -> Result<WakeResult, MolexError> {
    get_rt().block_on(wake_and_wait_async(profile, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_102_byte_magic_packet() {
        let mac = parse_mac_address("aa:bb:cc:dd:ee:ff").unwrap();
        assert_eq!(mac, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);

        let packet = build_magic_packet(mac);
        assert_eq!(packet.len(), 102);
        assert_eq!(&packet[..6], &[0xFF; 6]);
        for i in 0..16 {
            let offset = 6 + i * 6;
            assert_eq!(&packet[offset..offset + 6], &mac);
        }
    }

    #[test]
    fn parses_dash_and_raw_mac_formats() {
        assert_eq!(
            parse_mac_address("00-11-22-33-44-55").unwrap(),
            [0x00, 0x11, 0x22, 0x33, 0x44, 0x55]
        );
        assert_eq!(
            parse_mac_address("001122334455").unwrap(),
            [0x00, 0x11, 0x22, 0x33, 0x44, 0x55]
        );
        assert!(parse_mac_address("invalid-mac").is_err());
        assert!(parse_mac_address("ZZ:11:22:33:44:55").is_err());
    }

    #[test]
    fn parses_relay_spec_and_builds_safe_wol_command() {
        let p1 = parse_relay_spec("pi@100.64.0.99:2222", "daniel", 22);
        assert_eq!(p1.username, "pi");
        assert_eq!(p1.host, "100.64.0.99");
        assert_eq!(p1.ssh_port, 2222);

        let p2 = parse_relay_spec("100.64.0.88", "daniel", 22);
        assert_eq!(p2.username, "daniel");
        assert_eq!(p2.host, "100.64.0.88");
        assert_eq!(p2.ssh_port, 22);

        let cmd = build_relay_wol_command("AA:BB:CC:DD:EE:FF", "192.168.100.255").unwrap();
        assert!(cmd.contains("wakeonlan -i 192.168.100.255 aa:bb:cc:dd:ee:ff"));
        assert!(cmd.contains("aabbccddeeff"));
        assert!(build_relay_wol_command("AA:BB:CC:DD:EE:FF", "192.168.1.1; rm -rf /").is_err());
        assert!(is_tailscale_cgnat_ip("100.77.181.76".parse().unwrap()));
        assert!(!is_tailscale_cgnat_ip("192.168.100.172".parse().unwrap()));
    }

    #[test]
    fn parses_local_lan_broadcasts_excluding_tailscale_and_docker() {
        let sample = "\
1: lo    inet 127.0.0.1/8 scope host lo
3: wlp7s0    inet 192.168.100.46/24 brd 192.168.100.255 scope global dynamic noprefixroute wlp7s0
4: tailscale0    inet 100.78.72.127/32 scope global tailscale0
5: docker0    inet 172.17.0.1/16 brd 172.17.255.255 scope global docker0
6: br-6fcb299fc115    inet 172.22.0.1/16 brd 172.22.255.255 scope global br-6fcb299fc115
";
        let found = parse_ip_addr_broadcasts(sample);
        assert_eq!(
            found,
            vec![(
                Ipv4Addr::new(192, 168, 100, 46),
                Ipv4Addr::new(192, 168, 100, 255)
            )]
        );
    }
}
