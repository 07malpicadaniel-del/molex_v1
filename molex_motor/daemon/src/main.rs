mod monitor;
mod udp_server;
mod video_server;
mod virtual_device;

use std::sync::Arc;
use tokio::sync::{watch, RwLock};

use monitor::{detect_monitors, select_best_monitor, DaemonConfig};

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigint = signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = async {
                if let Some(ref mut s) = sigterm {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(ref mut s) = sigint {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = DaemonConfig::from_env_and_args();
    println!(
        "🚀 Iniciando Molex Host Daemon (PC-to-PC Engine, calidad={})...",
        config.quality.as_str()
    );

    let monitors = detect_monitors();
    if monitors.is_empty() {
        println!("⚠️  No se detectaron salidas Wayland activas aún; usando fallback.");
    } else {
        for m in &monitors {
            println!(
                "   • [{}] {} ({}x{}@{}Hz){}",
                m.compositor,
                m.name,
                m.width,
                m.height,
                m.refresh_hz,
                if m.focused { " [focused]" } else { "" }
            );
        }
    }

    let chosen_name = match config.monitor.clone() {
        Some(explicit) => explicit,
        None => select_best_monitor(&monitors).name,
    };

    println!("🖥️  Monitor seleccionado para streaming: {}", chosen_name);

    let active_output = Arc::new(RwLock::new(chosen_name));
    let active_quality = Arc::new(RwLock::new(config.quality));
    let (reconfig_tx, reconfig_rx) = watch::channel(0u64);
    let (release_all_tx, release_all_rx) = watch::channel(0u64);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let input_addr = format!("0.0.0.0:{}", config.input_port);
    let input_output = active_output.clone();
    let input_quality = active_quality.clone();
    let mut input_shutdown = shutdown_rx.clone();
    let input_task = tokio::spawn(async move {
        loop {
            if *input_shutdown.borrow() {
                break;
            }
            let failed = match udp_server::start_server(
                &input_addr,
                input_output.clone(),
                input_quality.clone(),
                reconfig_tx.clone(),
                release_all_rx.clone(),
                input_shutdown.clone(),
            )
            .await
            {
                Ok(_) => false,
                Err(e) => {
                    eprintln!("❌ Error en servidor UDP de Input: {}", e);
                    true
                }
            };

            if *input_shutdown.borrow() || !failed {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                _ = input_shutdown.changed() => {
                    if *input_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    let video_addr = format!("0.0.0.0:{}", config.video_port);
    let video_output = active_output.clone();
    let video_quality = active_quality.clone();
    let mut video_shutdown = shutdown_rx.clone();
    let video_task = tokio::spawn(async move {
        loop {
            if *video_shutdown.borrow() {
                break;
            }
            let failed = tokio::select! {
                res = video_server::start_video_server(
                    &video_addr,
                    video_output.clone(),
                    video_quality.clone(),
                    reconfig_rx.clone(),
                    release_all_tx.clone(),
                    config.clone(),
                ) => match res {
                    Ok(_) => false,
                    Err(e) => {
                        eprintln!("❌ Error en servidor TCP de Video: {}", e);
                        true
                    }
                },
                _ = video_shutdown.changed() => {
                    if *video_shutdown.borrow() {
                        break;
                    }
                    false
                }
            };

            if *video_shutdown.borrow() || !failed {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });

    wait_for_shutdown_signal().await;
    println!("🛑 Señal de apagado recibida; liberando dispositivos virtuales limpiamente...");
    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        async {
            let _ = tokio::join!(input_task, video_task);
        },
    )
    .await;

    Ok(())
}
