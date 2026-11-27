import React, { useCallback, useEffect, useRef, useState } from "react";
import {
  AlertTriangle,
  ChevronDown,
  ChevronUp,
  Gauge,
  Keyboard,
  Maximize2,
  Minimize2,
  Monitor,
  Power,
  RefreshCw,
  Shield,
  Terminal,
  Wifi,
} from "lucide-react";
import { YuvCanvas } from "../components/YuvCanvas";
import {
  LINUX_KEY_LEFTMETA,
  WM_COMBO_PRESETS,
  mapBrowserKeyCode,
} from "../lib/evdevKeymap";
import { molexApi } from "../lib/tauriApi";
import type {
  DesktopSettings,
  DeviceProfile,
  MonitorInfo,
  StreamQuality,
  StreamStats,
  TailscaleStatus,
  VideoEndpointInfo,
} from "../types/molex";

interface RemoteScreenProps {
  activeDevice: DeviceProfile | null;
  activeHost: string | null;
  monitors: MonitorInfo[];
  selectedMonitor: string | null;
  streamQuality: StreamQuality;
  videoEndpoint: VideoEndpointInfo | null;
  tailscaleStatus: TailscaleStatus | null;
  settings: DesktopSettings;
  onSelectMonitor: (name: string) => Promise<void>;
  onSelectQuality: (quality: StreamQuality) => Promise<void>;
  onRefreshMonitors: () => Promise<void>;
  onDisconnect: () => Promise<void>;
  onNavigateDevices: () => void;
  onNavigateSsh: () => void;
}

const QUALITY_OPTIONS: { id: StreamQuality; label: string; hint: string }[] = [
  { id: "low", label: "720p30 Ligero", hint: "2.5 Mbps · Wi-Fi 2.4 GHz / Laptop ligera" },
  { id: "balanced", label: "1080p30", hint: "5 Mbps · Equilibrado (por defecto)" },
  { id: "high", label: "1080p60", hint: "10 Mbps · Resolución nativa a 60 FPS" },
];

export const RemoteScreen: React.FC<RemoteScreenProps> = ({
  activeDevice,
  activeHost,
  monitors,
  selectedMonitor,
  streamQuality,
  videoEndpoint,
  tailscaleStatus,
  settings,
  onSelectMonitor,
  onSelectQuality,
  onRefreshMonitors,
  onDisconnect,
  onNavigateDevices,
  onNavigateSsh,
}) => {
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const pressedKeysRef = useRef<Set<number>>(new Set());
  const wsInputSenderRef = useRef<((datagram: string) => boolean) | null>(null);

  const [hudVisible, setHudVisible] = useState(true);
  const [monitorMenuOpen, setMonitorMenuOpen] = useState(false);
  const [qualityMenuOpen, setQualityMenuOpen] = useState(false);
  const [combosMenuOpen, setCombosMenuOpen] = useState(false);
  const [switchingQuality, setSwitchingQuality] = useState(false);
  const [stickySuper, setStickySuper] = useState(settings.sticky_super_default);
  const [isFullscreen, setIsFullscreen] = useState(false);

  const [stats, setStats] = useState<StreamStats | null>(videoEndpoint?.stats ?? null);
  const [canvasMetrics, setCanvasMetrics] = useState<{
    width: number;
    height: number;
    fps: number;
  } | null>(null);
  const [rttMs, setRttMs] = useState<number | null>(null);

  useEffect(() => {
    setStickySuper(settings.sticky_super_default);
  }, [settings.sticky_super_default]);

  const registerWsSender = useCallback(
    (sender: ((datagram: string) => boolean) | null) => {
      wsInputSenderRef.current = sender;
    },
    []
  );

  const sendKeyFast = useCallback((linuxCode: number, stateVal: 0 | 1 | 2) => {
    if (!wsInputSenderRef.current?.(`K:${linuxCode}:${stateVal}`)) {
      molexApi.inputKey(linuxCode, stateVal);
    }
  }, []);

  const releaseAllKeys = useCallback(() => {
    if (pressedKeysRef.current.size > 0) {
      pressedKeysRef.current.forEach((code) => {
        sendKeyFast(code, 0);
      });
      pressedKeysRef.current.clear();
    }
    // Enviar siempre RELEASE_ALL para liberar modificadores en el host aunque WebKitGTK haya omitido keyup
    if (!wsInputSenderRef.current?.("RELEASE_ALL")) {
      molexApi.inputReleaseAll();
    }
  }, [sendKeyFast]);

  useEffect(() => {
    const handleVisibilityChange = () => {
      if (document.hidden) releaseAllKeys();
    };
    window.addEventListener("blur", releaseAllKeys);
    window.addEventListener("beforeunload", releaseAllKeys);
    document.addEventListener("visibilitychange", handleVisibilityChange);
    return () => {
      window.removeEventListener("blur", releaseAllKeys);
      window.removeEventListener("beforeunload", releaseAllKeys);
      document.removeEventListener("visibilitychange", handleVisibilityChange);
      releaseAllKeys();
    };
  }, [releaseAllKeys]);

  // Poll local de stats cada 1s (cero tráfico de red) y RTT remoto cada 3s
  useEffect(() => {
    if (!activeDevice || !activeHost) return;
    let cancelled = false;
    let tick = 0;

    const poll = async () => {
      tick += 1;
      try {
        const st = await molexApi.getStreamStats();
        if (!cancelled) setStats(st);

        if (tick === 1 || tick % 3 === 0) {
          const ping = await molexApi
            .measureLatency(activeHost, activeDevice.video_port)
            .catch(() => null);
          if (!cancelled && ping !== null) setRttMs(ping);
        }
      } catch {
        // Ignorar errores transitorios
      }
    };

    poll();
    const id = window.setInterval(poll, 1000);
    return () => {
      cancelled = true;
      clearInterval(id);
    };
  }, [activeDevice, activeHost]);

  const handleFrameMetrics = useCallback(
    (m: { width: number; height: number; fps: number }) => {
      setCanvasMetrics(m);
    },
    []
  );

  const handleKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    e.preventDefault();
    e.stopPropagation();
    const linuxCode = mapBrowserKeyCode(e.code);
    if (linuxCode === null) return;

    if (e.repeat) {
      sendKeyFast(linuxCode, 2);
      return;
    }

    if (stickySuper && linuxCode !== LINUX_KEY_LEFTMETA) {
      sendKeyFast(LINUX_KEY_LEFTMETA, 1);
      sendKeyFast(linuxCode, 1);
      pressedKeysRef.current.add(LINUX_KEY_LEFTMETA);
      pressedKeysRef.current.add(linuxCode);
      return;
    }

    pressedKeysRef.current.add(linuxCode);
    sendKeyFast(linuxCode, 1);
  };

  const handleKeyUp = (e: React.KeyboardEvent<HTMLDivElement>) => {
    e.preventDefault();
    e.stopPropagation();
    const linuxCode = mapBrowserKeyCode(e.code);
    if (linuxCode === null) return;

    pressedKeysRef.current.delete(linuxCode);
    sendKeyFast(linuxCode, 0);

    if (stickySuper && linuxCode !== LINUX_KEY_LEFTMETA) {
      pressedKeysRef.current.delete(LINUX_KEY_LEFTMETA);
      sendKeyFast(LINUX_KEY_LEFTMETA, 0);
    }
  };

  const sendCombo = async (keycodes: number[]) => {
    setCombosMenuOpen(false);
    await molexApi.inputKeyCombo(keycodes);
    viewportRef.current?.focus();
  };

  const handleQualityChange = async (q: StreamQuality) => {
    setQualityMenuOpen(false);
    if (q === streamQuality) {
      viewportRef.current?.focus();
      return;
    }
    setSwitchingQuality(true);
    try {
      await onSelectQuality(q);
    } finally {
      setSwitchingQuality(false);
      viewportRef.current?.focus();
    }
  };

  const toggleFullscreen = async () => {
    const next = !isFullscreen;
    setIsFullscreen(next);
    await molexApi.setFullscreen(next);
  };

  if (!activeDevice || !activeHost) {
    return (
      <div className="flex h-full flex-col items-center justify-center bg-molex-bg p-8 text-center">
        <Monitor className="h-12 w-12 text-molex-accent" />
        <h2 className="mt-4 text-xl font-bold text-molex-text">Sin sesión remota activa</h2>
        <p className="mt-1 max-w-md text-sm text-molex-muted">
          Selecciona un equipo guardado o un nodo de Tailscale en la pestaña Dispositivos para
          iniciar la transmisión H.264 de baja latencia.
        </p>
        <button
          type="button"
          onClick={onNavigateDevices}
          className="mt-6 rounded-lg bg-molex-accent px-5 py-2.5 text-sm font-semibold text-molex-bg hover:bg-molex-light"
        >
          Ir a Dispositivos
        </button>
      </div>
    );
  }

  const activeMonitorObj = monitors.find((m) => m.name === selectedMonitor);
  const displayFps = canvasMetrics?.fps ?? stats?.fps ?? 0;
  const displayW = canvasMetrics?.width || stats?.width || activeMonitorObj?.width || 0;
  const displayH = canvasMetrics?.height || stats?.height || activeMonitorObj?.height || 0;
  const isViaTailscale = activeHost.startsWith("100.");
  const activeQualityMeta =
    QUALITY_OPTIONS.find((q) => q.id === streamQuality) ?? QUALITY_OPTIONS[1];

  return (
    <div
      ref={viewportRef}
      tabIndex={0}
      onKeyDown={handleKeyDown}
      onKeyUp={handleKeyUp}
      onBlur={releaseAllKeys}
      className="relative flex h-full w-full flex-col bg-black focus:outline-none"
    >
      {/* Video Viewport */}
      <YuvCanvas
        wsUrl={videoEndpoint?.ws_url ?? null}
        hideLocalCursor={settings.hide_local_cursor_in_stream}
        onMouseMoveNorm={(x, y) => molexApi.inputMouseMove(x, y)}
        onMouseButtonNorm={(x, y, btn, pressed) =>
          molexApi.inputMouseButton(x, y, btn, pressed)
        }
        onWheelInput={(dx, dy) => molexApi.inputWheel(dx, dy)}
        onFrameMetrics={handleFrameMetrics}
        onFocusCanvas={() => viewportRef.current?.focus()}
        onRegisterInputSender={registerWsSender}
      />

      {/* Connecting / Error Non-Blocking Banner */}
      {stats && !stats.connected && (
        <div className="pointer-events-auto absolute inset-0 flex items-center justify-center bg-black/75 backdrop-blur-sm">
          <div
            className={`max-w-lg rounded-2xl border bg-molex-surface p-6 text-center shadow-2xl ${
              !stats.active && stats.error?.includes("0 bytes")
                ? "border-red-500/50"
                : "border-molex-variant"
            }`}
          >
            <AlertTriangle
              className={`mx-auto h-10 w-10 ${
                !stats.active && stats.error?.includes("0 bytes")
                  ? "text-red-400"
                  : "text-amber-400"
              }`}
            />
            <h3 className="mt-3 text-base font-bold text-molex-text">
              {!stats.active && stats.error?.includes("0 bytes")
                ? `Stream H.264 detenido en ${activeHost}:${activeDevice.video_port}`
                : `Esperando stream H.264 en ${activeHost}:${activeDevice.video_port}`}
            </h3>
            <p
              className={`mt-1.5 text-xs ${
                !stats.active && stats.error?.includes("0 bytes")
                  ? "text-red-200"
                  : "text-molex-muted"
              }`}
            >
              {stats.error ||
                "Conectando al socket TLS/TCP de molex_daemon..."}
            </p>
            {!stats.active && stats.error?.includes("0 bytes") && (
              <p className="mt-2.5 rounded-lg border border-molex-variant bg-molex-bg/80 px-3 py-2 text-left font-mono text-[11px] text-molex-muted">
                Verifica en el host: permisos de grupos <span className="text-molex-light">video,render</span> en{" "}
                <span className="text-molex-light">/dev/dri/renderD128</span>, driver{" "}
                <span className="text-molex-light">LIBVA_DRIVER_NAME=iHD</span> o la salida de{" "}
                <span className="text-molex-light">molex_daemon</span> en Terminal SSH.
              </p>
            )}
            <div className="mt-5 flex flex-wrap justify-center gap-2.5">
              <button
                type="button"
                onClick={async () => {
                  await molexApi.restartVideoStream();
                  const st = await molexApi.getStreamStats().catch(() => null);
                  if (st) setStats(st);
                }}
                className="inline-flex items-center gap-1.5 rounded-lg bg-molex-accent px-4 py-2 text-xs font-semibold text-molex-bg hover:bg-molex-light"
              >
                <RefreshCw className="h-3.5 w-3.5" />
                Reintentar Video
              </button>
              <button
                type="button"
                onClick={onNavigateSsh}
                className="inline-flex items-center gap-1.5 rounded-lg border border-molex-variant bg-molex-bg px-4 py-2 text-xs font-medium text-molex-text hover:bg-molex-variant"
              >
                <Terminal className="h-3.5 w-3.5" />
                Abrir Terminal SSH
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Floating Top HUD Bar */}
      <div className="pointer-events-none absolute inset-x-0 top-3 z-30 flex flex-col items-center px-4">
        {hudVisible ? (
          <div className="pointer-events-auto flex flex-wrap items-center gap-2 rounded-2xl border border-white/10 bg-molex-surface/90 px-3 py-2 shadow-2xl backdrop-blur-md">
            {/* Monitor Selector */}
            <div className="relative">
              <button
                type="button"
                onClick={() => {
                  setMonitorMenuOpen(!monitorMenuOpen);
                  setQualityMenuOpen(false);
                  setCombosMenuOpen(false);
                }}
                className="inline-flex items-center gap-1.5 rounded-lg bg-molex-bg/90 px-2.5 py-1.5 text-xs font-medium text-molex-text hover:bg-molex-variant"
              >
                <Monitor className="h-3.5 w-3.5 text-molex-accent" />
                <span>{selectedMonitor || "Monitor auto"}</span>
                <ChevronDown className="h-3.5 w-3.5 text-molex-muted" />
              </button>

              {monitorMenuOpen && (
                <div className="absolute left-0 top-full mt-2 w-60 rounded-xl border border-molex-variant bg-molex-surface p-1.5 shadow-2xl">
                  <div className="flex items-center justify-between px-2.5 py-1 text-[10px] font-semibold uppercase tracking-wider text-molex-muted">
                    <span>Monitores Wayland</span>
                    <button
                      type="button"
                      onClick={() => onRefreshMonitors()}
                      className="rounded p-1 hover:bg-molex-variant hover:text-molex-text"
                    >
                      <RefreshCw className="h-3 w-3" />
                    </button>
                  </div>
                  {monitors.length === 0 ? (
                    <div className="px-2.5 py-2 text-xs text-molex-muted">
                      Sin monitores detectados por SSH
                    </div>
                  ) : (
                    monitors.map((m) => (
                      <button
                        key={m.name}
                        type="button"
                        onClick={async () => {
                          setMonitorMenuOpen(false);
                          await onSelectMonitor(m.name);
                          viewportRef.current?.focus();
                        }}
                        className={`flex w-full items-center justify-between rounded-lg px-2.5 py-2 text-left text-xs ${
                          m.name === selectedMonitor
                            ? "bg-molex-accent/20 font-semibold text-molex-light"
                            : "text-molex-text hover:bg-molex-variant"
                        }`}
                      >
                        <span>
                          {m.name}{" "}
                          <span className="text-[10px] text-molex-muted">({m.compositor})</span>
                        </span>
                        <span className="font-mono text-[10px] text-molex-muted">
                          {m.width}×{m.height}@{m.refresh_hz}
                        </span>
                      </button>
                    ))
                  )}
                </div>
              )}
            </div>

            {/* Quality Profile Quick Selector */}
            <div className="relative">
              <button
                type="button"
                disabled={switchingQuality}
                onClick={() => {
                  setQualityMenuOpen(!qualityMenuOpen);
                  setMonitorMenuOpen(false);
                  setCombosMenuOpen(false);
                }}
                title="Cambiar perfil de calidad/bitrate en el host"
                className="inline-flex items-center gap-1.5 rounded-lg bg-molex-bg/90 px-2.5 py-1.5 text-xs font-medium text-molex-text hover:bg-molex-variant disabled:opacity-60"
              >
                <Gauge className="h-3.5 w-3.5 text-molex-accent" />
                <span>{switchingQuality ? "Cambiando..." : activeQualityMeta.label}</span>
                <ChevronDown className="h-3.5 w-3.5 text-molex-muted" />
              </button>

              {qualityMenuOpen && (
                <div className="absolute left-0 top-full mt-2 w-64 rounded-xl border border-molex-variant bg-molex-surface p-1.5 shadow-2xl">
                  <div className="px-2.5 py-1 text-[10px] font-semibold uppercase tracking-wider text-molex-muted">
                    Perfil de Calidad H.264
                  </div>
                  {QUALITY_OPTIONS.map((opt) => (
                    <button
                      key={opt.id}
                      type="button"
                      onClick={() => handleQualityChange(opt.id)}
                      className={`flex w-full flex-col rounded-lg px-2.5 py-2 text-left transition ${
                        opt.id === streamQuality
                          ? "bg-molex-accent/20 text-molex-light"
                          : "text-molex-text hover:bg-molex-variant"
                      }`}
                    >
                      <span className="text-xs font-semibold">{opt.label}</span>
                      <span className="text-[10px] text-molex-muted">{opt.hint}</span>
                    </button>
                  ))}
                </div>
              )}
            </div>

            <div className="h-5 w-px bg-molex-variant" />

            {/* Quick WM Shortcuts */}
            <button
              type="button"
              onClick={() => sendCombo(WM_COMBO_PRESETS[0].keycodes)}
              title="Enviar Super + Enter al compositor remoto"
              className="rounded-lg bg-molex-variant/80 px-2.5 py-1.5 font-mono text-[11px] font-semibold text-molex-light hover:bg-molex-accent hover:text-molex-bg"
            >
              Super+Enter
            </button>
            <button
              type="button"
              onClick={() => sendCombo(WM_COMBO_PRESETS[1].keycodes)}
              title="Enviar Ctrl + Alt + T"
              className="rounded-lg bg-molex-variant/80 px-2.5 py-1.5 font-mono text-[11px] font-semibold text-molex-light hover:bg-molex-accent hover:text-molex-bg"
            >
              Ctrl+Alt+T
            </button>

            {/* More combos dropdown */}
            <div className="relative">
              <button
                type="button"
                onClick={() => {
                  setCombosMenuOpen(!combosMenuOpen);
                  setMonitorMenuOpen(false);
                  setQualityMenuOpen(false);
                }}
                className="inline-flex items-center gap-1 rounded-lg bg-molex-bg/90 px-2.5 py-1.5 text-xs font-medium text-molex-text hover:bg-molex-variant"
              >
                <Keyboard className="h-3.5 w-3.5 text-molex-accent" />
                <span>Combos</span>
                <ChevronDown className="h-3.5 w-3.5 text-molex-muted" />
              </button>
              {combosMenuOpen && (
                <div className="absolute left-0 top-full mt-2 w-60 rounded-xl border border-molex-variant bg-molex-surface p-1.5 shadow-2xl">
                  {WM_COMBO_PRESETS.map((combo) => (
                    <button
                      key={combo.id}
                      type="button"
                      onClick={() => sendCombo(combo.keycodes)}
                      className="flex w-full items-center justify-between rounded-lg px-2.5 py-2 text-left text-xs text-molex-text hover:bg-molex-variant"
                    >
                      <span className="font-mono font-semibold text-molex-light">
                        {combo.label}
                      </span>
                      <span className="truncate pl-2 text-[10px] text-molex-muted">
                        {combo.description}
                      </span>
                    </button>
                  ))}
                </div>
              )}
            </div>

            {/* Sticky Super Toggle */}
            <button
              type="button"
              onClick={() => {
                setStickySuper(!stickySuper);
                viewportRef.current?.focus();
              }}
              title="Sticky Super: antepone tecla Super remota a cada tecla presionada"
              className={`rounded-lg px-2.5 py-1.5 text-xs font-semibold transition ${
                stickySuper
                  ? "bg-amber-500/25 text-amber-200 ring-1 ring-amber-400/50"
                  : "bg-molex-bg/90 text-molex-muted hover:bg-molex-variant hover:text-molex-text"
              }`}
            >
              Super Lock {stickySuper ? "ON" : "OFF"}
            </button>

            <div className="h-5 w-px bg-molex-variant" />

            {/* Route (LAN vs Tailscale) & Latency Badges */}
            <div
              title={`Host activo: ${activeHost}${tailscaleStatus?.is_running ? " (Tailscale disponible)" : ""}`}
              className="inline-flex items-center gap-1.5 rounded-lg bg-molex-bg/90 px-2.5 py-1.5 text-[11px]"
            >
              {isViaTailscale ? (
                <Shield className="h-3.5 w-3.5 text-sky-400" />
              ) : (
                <Wifi className="h-3.5 w-3.5 text-emerald-400" />
              )}
              <span className="font-semibold text-molex-text">
                {isViaTailscale ? "Tailscale" : "LAN"}
              </span>
            </div>

            <div className="inline-flex items-center gap-2 rounded-lg bg-molex-bg/90 px-2.5 py-1.5 font-mono text-[11px] text-molex-light">
              {stats?.encrypted && (
                <span className="font-semibold text-emerald-300">TLS 1.3</span>
              )}
              {stats?.hw_accel && (
                <span
                  className={
                    stats.hw_accel === "VA-API"
                      ? "font-semibold text-cyan-300"
                      : "text-molex-muted"
                  }
                >
                  {stats.hw_accel}
                </span>
              )}
              <span className="text-emerald-400">{displayFps.toFixed(0)} FPS</span>
              {displayW > 0 && (
                <span className="text-molex-muted">
                  {displayW}×{displayH}
                </span>
              )}
              {rttMs !== null && <span className="text-amber-300">{rttMs} ms</span>}
              {stats && stats.decode_ms > 0 && (
                <span className="text-molex-light">dec {stats.decode_ms.toFixed(1)}ms</span>
              )}
            </div>

            {/* Fullscreen & Disconnect & Collapse HUD */}
            <button
              type="button"
              onClick={toggleFullscreen}
              title={isFullscreen ? "Salir de pantalla completa" : "Pantalla completa"}
              className="rounded-lg bg-molex-bg/90 p-1.5 text-molex-text hover:bg-molex-variant"
            >
              {isFullscreen ? (
                <Minimize2 className="h-4 w-4" />
              ) : (
                <Maximize2 className="h-4 w-4" />
              )}
            </button>

            <button
              type="button"
              onClick={onDisconnect}
              title="Desconectar sesión"
              className="inline-flex items-center gap-1 rounded-lg bg-red-500/20 px-2.5 py-1.5 text-xs font-semibold text-red-300 hover:bg-red-500/30"
            >
              <Power className="h-3.5 w-3.5" />
              <span>Salir</span>
            </button>

            <button
              type="button"
              onClick={() => setHudVisible(false)}
              title="Ocultar barra flotante"
              className="rounded-lg p-1.5 text-molex-muted hover:bg-molex-variant hover:text-molex-text"
            >
              <ChevronUp className="h-4 w-4" />
            </button>
          </div>
        ) : (
          <button
            type="button"
            onClick={() => setHudVisible(true)}
            className="pointer-events-auto inline-flex items-center gap-1.5 rounded-full border border-white/10 bg-molex-surface/80 px-3 py-1 text-xs text-molex-light backdrop-blur hover:bg-molex-variant"
          >
            <ChevronDown className="h-3.5 w-3.5 text-molex-accent" />
            <span>
              {activeDevice.name} · {isViaTailscale ? "Tailscale" : "LAN"} · {displayFps.toFixed(0)} FPS
            </span>
          </button>
        )}
      </div>
    </div>
  );
};
