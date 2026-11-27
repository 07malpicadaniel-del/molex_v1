import { useCallback, useEffect, useRef, useState } from "react";
import { Sidebar } from "./components/Sidebar";
import { molexApi } from "./lib/tauriApi";
import { DevicesScreen } from "./screens/DevicesScreen";
import { MetricsScreen } from "./screens/MetricsScreen";
import { RemoteScreen } from "./screens/RemoteScreen";
import { SettingsScreen } from "./screens/SettingsScreen";
import { SshScreen } from "./screens/SshScreen";
import type {
  DesktopSettings,
  DeviceProfile,
  MonitorInfo,
  NavTab,
  StreamQuality,
  TailscaleStatus,
  TerminalEntry,
  VideoEndpointInfo,
  WakeProgress,
} from "./types/molex";

const DEFAULT_SETTINGS: DesktopSettings = {
  target_fps: 60,
  auto_connect_after_wol: true,
  hide_local_cursor_in_stream: false,
  sticky_super_default: false,
  decoder_threads: 4,
  stream_quality: "balanced",
};

export function App() {
  const [activeTab, setActiveTab] = useState<NavTab>("devices");
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);

  const [devices, setDevices] = useState<DeviceProfile[]>([]);
  const [settings, setSettings] = useState<DesktopSettings>(DEFAULT_SETTINGS);

  const [tailscaleStatus, setTailscaleStatus] = useState<TailscaleStatus | null>(null);
  const [tailscaleLoading, setTailscaleLoading] = useState(false);
  const [tailscaleError, setTailscaleError] = useState<string | null>(null);

  const [wakingDevices, setWakingDevices] = useState<Record<string, WakeProgress>>({});
  const [connectingDeviceId, setConnectingDeviceId] = useState<string | null>(null);

  const [activeDevice, setActiveDevice] = useState<DeviceProfile | null>(null);
  const [activeHost, setActiveHost] = useState<string | null>(null);
  const [monitors, setMonitors] = useState<MonitorInfo[]>([]);
  const [selectedMonitor, setSelectedMonitor] = useState<string | null>(null);
  const [videoEndpoint, setVideoEndpoint] = useState<VideoEndpointInfo | null>(null);

  const [sshCwd, setSshCwd] = useState<string>("");
  const [terminalLogs, setTerminalLogs] = useState<TerminalEntry[]>([]);

  const devicesRef = useRef<DeviceProfile[]>([]);
  const settingsRef = useRef<DesktopSettings>(DEFAULT_SETTINGS);
  const autoConnectHandledRef = useRef<Set<string>>(new Set());

  useEffect(() => {
    devicesRef.current = devices;
  }, [devices]);

  useEffect(() => {
    settingsRef.current = settings;
  }, [settings]);

  const refreshTailscale = useCallback(async () => {
    setTailscaleLoading(true);
    try {
      const status = await molexApi.getTailscaleStatus();
      setTailscaleStatus(status);
      setTailscaleError(null);
    } catch (err) {
      setTailscaleError(String(err));
    } finally {
      setTailscaleLoading(false);
    }
  }, []);

  const handleConnectDevice = useCallback(async (profile: DeviceProfile) => {
    setConnectingDeviceId(profile.id);
    try {
      const summary = await molexApi.connectDevice(profile);
      setActiveDevice(summary.device);
      setActiveHost(summary.host_used);
      setMonitors(summary.monitors);
      const focused =
        summary.monitors.find((m) => m.focused)?.name ?? summary.monitors[0]?.name ?? null;
      setSelectedMonitor(focused);
      setVideoEndpoint(summary.video_endpoint);
      setSshCwd(summary.cwd);

      const now = new Date().toLocaleTimeString();
      const routeTag = summary.via_tailscale ? "Tailscale" : "LAN Directo";
      const rttTag = summary.route_rtt_ms ? ` · ${summary.route_rtt_ms}ms` : "";
      const bootEntries: TerminalEntry[] = [
        {
          id: `${Date.now()}-conn`,
          kind: summary.ssh_connected ? "info" : "error",
          text: summary.ssh_connected
            ? `Conectado por SSH (${routeTag}${rttTag}) a ${summary.device.username}@${summary.host_used} (${summary.cwd || "~"})`
            : `SSH no disponible: ${summary.ssh_error || "Error de autenticación/red"}`,
          timestamp: now,
        },
      ];
      setTerminalLogs(bootEntries);
      setActiveTab("remote");
    } finally {
      setConnectingDeviceId(null);
    }
  }, []);

  useEffect(() => {
    molexApi.listDevices().then(setDevices).catch(console.error);
    molexApi.getSettings().then(setSettings).catch(console.error);
    refreshTailscale();

    let unlistenWake: (() => void) | null = null;
    let unlistenMac: (() => void) | null = null;
    molexApi
      .onWakeProgress((progress) => {
        setWakingDevices((prev) => ({ ...prev, [progress.device_id]: progress }));

        if (
          progress.stage === "ready" &&
          settingsRef.current.auto_connect_after_wol &&
          !autoConnectHandledRef.current.has(progress.device_id)
        ) {
          autoConnectHandledRef.current.add(progress.device_id);
          const saved = devicesRef.current.find((d) => d.id === progress.device_id);
          if (saved) {
            const resolvedHost = progress.resolved_host || saved.host;
            const viaTs = resolvedHost.startsWith("100.");
            const resolvedProfile: DeviceProfile = viaTs
              ? {
                  ...saved,
                  host: saved.host || resolvedHost,
                  tailscale_ip: saved.tailscale_ip || resolvedHost,
                }
              : {
                  ...saved,
                  host: resolvedHost,
                };
            handleConnectDevice(resolvedProfile).catch(console.error);
          }
        }
      })
      .then((fn) => {
        unlistenWake = fn;
      })
      .catch(console.error);

    molexApi
      .onMacDetected(({ device_id, mac_address }) => {
        setDevices((prev) =>
          prev.map((d) => (d.id === device_id ? { ...d, mac_address } : d))
        );
        setActiveDevice((prev) =>
          prev && prev.id === device_id ? { ...prev, mac_address } : prev
        );
      })
      .then((fn) => {
        unlistenMac = fn;
      })
      .catch(console.error);

    return () => {
      unlistenWake?.();
      unlistenMac?.();
    };
  }, [refreshTailscale, handleConnectDevice]);

  const handleToggleTailscale = async (enable: boolean) => {
    setTailscaleLoading(true);
    try {
      const status = await molexApi.toggleTailscale(enable);
      setTailscaleStatus(status);
      setTailscaleError(null);
    } catch (err) {
      setTailscaleError(String(err));
    } finally {
      setTailscaleLoading(false);
    }
  };

  const handleSaveDevice = async (device: DeviceProfile) => {
    const updated = await molexApi.saveDevice(device);
    setDevices(updated);
  };

  const handleDeleteDevice = async (deviceId: string) => {
    const updated = await molexApi.deleteDevice(deviceId);
    setDevices(updated);
    if (activeDevice?.id === deviceId) {
      await handleDisconnect();
    }
  };

  const handleWakeDevice = async (profile: DeviceProfile) => {
    autoConnectHandledRef.current.delete(profile.id);
    await molexApi.wakeAndWaitDevice(profile);
  };

  const handleDisconnect = async () => {
    await molexApi.disconnectDevice();
    await molexApi.setFullscreen(false);
    setActiveDevice(null);
    setActiveHost(null);
    setMonitors([]);
    setSelectedMonitor(null);
    setVideoEndpoint(null);
    setSshCwd("");
    setActiveTab("devices");
  };

  const handleSelectMonitor = async (monitorName: string) => {
    setSelectedMonitor(monitorName);
    await molexApi.switchMonitor(monitorName);
    const endpoint = await molexApi.getVideoEndpoint();
    setVideoEndpoint(endpoint);
  };

  const handleSelectQuality = async (quality: StreamQuality) => {
    const saved = await molexApi.setStreamQuality(quality);
    setSettings((prev) => ({ ...prev, stream_quality: saved }));
    const endpoint = await molexApi.getVideoEndpoint();
    setVideoEndpoint(endpoint);
  };

  const handleRefreshMonitors = async () => {
    const list = await molexApi.getMonitors();
    setMonitors(list);
    if (!selectedMonitor && list.length > 0) {
      setSelectedMonitor(list.find((m) => m.focused)?.name ?? list[0].name);
    }
  };

  const handleExecuteSshCommand = async (cmd: string) => {
    if (!activeDevice || !activeHost) return;
    const promptSnapshot = `${activeDevice.username}@${activeHost}:${sshCwd || "~"} $`;
    const ts = new Date().toLocaleTimeString();

    setTerminalLogs((prev) => [
      ...prev,
      {
        id: `${Date.now()}-cmd`,
        kind: "command",
        prompt: promptSnapshot,
        text: cmd,
        timestamp: ts,
      },
    ]);

    try {
      const res = await molexApi.executeSshCommand(cmd);
      setSshCwd(res.cwd);
      setTerminalLogs((prev) => [
        ...prev,
        {
          id: `${Date.now()}-out`,
          kind: res.exit_code !== null && res.exit_code !== 0 ? "error" : "output",
          text: res.output,
          timestamp: new Date().toLocaleTimeString(),
        },
      ]);
    } catch (err) {
      setTerminalLogs((prev) => [
        ...prev,
        {
          id: `${Date.now()}-err`,
          kind: "error",
          text: String(err),
          timestamp: new Date().toLocaleTimeString(),
        },
      ]);
    }
  };

  const handleUpdateSettings = async (next: DesktopSettings) => {
    const saved = await molexApi.saveSettings(next);
    setSettings(saved);
  };

  return (
    <div className="flex h-screen w-screen overflow-hidden bg-molex-bg text-molex-text">
      <Sidebar
        activeTab={activeTab}
        onSelectTab={setActiveTab}
        collapsed={sidebarCollapsed}
        onToggleCollapse={() => setSidebarCollapsed((c) => !c)}
        activeDevice={activeDevice}
        activeHost={activeHost}
        tailscaleStatus={tailscaleStatus}
        onDisconnect={handleDisconnect}
      />

      <main className="min-w-0 flex-1 overflow-hidden">
        {activeTab === "devices" && (
          <DevicesScreen
            devices={devices}
            tailscaleStatus={tailscaleStatus}
            tailscaleLoading={tailscaleLoading}
            tailscaleError={tailscaleError}
            wakingDevices={wakingDevices}
            connectingDeviceId={connectingDeviceId}
            activeDeviceId={activeDevice?.id ?? null}
            onRefreshTailscale={refreshTailscale}
            onToggleTailscale={handleToggleTailscale}
            onSaveDevice={handleSaveDevice}
            onDeleteDevice={handleDeleteDevice}
            onConnectDevice={handleConnectDevice}
            onWakeDevice={handleWakeDevice}
          />
        )}

        {activeTab === "remote" && (
          <RemoteScreen
            activeDevice={activeDevice}
            activeHost={activeHost}
            monitors={monitors}
            selectedMonitor={selectedMonitor}
            streamQuality={settings.stream_quality ?? "balanced"}
            videoEndpoint={videoEndpoint}
            tailscaleStatus={tailscaleStatus}
            settings={settings}
            onSelectMonitor={handleSelectMonitor}
            onSelectQuality={handleSelectQuality}
            onRefreshMonitors={handleRefreshMonitors}
            onDisconnect={handleDisconnect}
            onNavigateDevices={() => setActiveTab("devices")}
            onNavigateSsh={() => setActiveTab("ssh")}
          />
        )}

        {activeTab === "ssh" && (
          <SshScreen
            activeDevice={activeDevice}
            activeHost={activeHost}
            cwd={sshCwd}
            logs={terminalLogs}
            onExecuteCommand={handleExecuteSshCommand}
            onClearLogs={() => setTerminalLogs([])}
            onNavigateDevices={() => setActiveTab("devices")}
          />
        )}

        {activeTab === "metrics" && (
          <MetricsScreen
            activeDevice={activeDevice}
            activeHost={activeHost}
            onNavigateDevices={() => setActiveTab("devices")}
          />
        )}

        {activeTab === "settings" && (
          <SettingsScreen settings={settings} onUpdateSettings={handleUpdateSettings} />
        )}
      </main>
    </div>
  );
}

export default App;
