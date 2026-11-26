package com.example.molex_v1

import androidx.compose.ui.graphics.ImageBitmap
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.example.molex_v1.data.db.DeviceDao
import com.example.molex_v1.data.db.DeviceEntity
import com.example.molex_v1.utils.StreamTelemetry
import com.example.molex_v1.utils.stripAnsiCodes
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import uniffi.client.MolexInputClient
import uniffi.client.MolexVideoClient
import uniffi.client.ServerProfile
import uniffi.client.SystemMetrics

sealed class VideoState {
    object Idle : VideoState()
    object Loading : VideoState()
    data class Success(val frame: ImageBitmap) : VideoState()
    data class Error(val message: String) : VideoState()
}

class MolexViewModel(
    private val deviceDao: DeviceDao
) : ViewModel() {

    // Clientes nativos Rust. Los mantenemos nulos hasta conectarnos
    private var videoClient: MolexVideoClient? = null
    private var inputClient: MolexInputClient? = null

    // Jobs de corrutinas para poder cancelarlos al cambiar de servidor
    private var videoJob: Job? = null
    private var metricsJob: Job? = null

    private val _activeHost = MutableStateFlow<String?>(null)
    val activeHost = _activeHost.asStateFlow()

    private val _isConnected = MutableStateFlow(false)
    val isConnected = _isConnected.asStateFlow()

    private val _currentFrame = MutableStateFlow<ImageBitmap?>(null)
    val currentFrame = _currentFrame.asStateFlow()

    private val _videoState = MutableStateFlow<VideoState>(VideoState.Idle)
    val videoState = _videoState.asStateFlow()

    private val _streamTelemetry = MutableStateFlow(StreamTelemetry())
    val streamTelemetry = _streamTelemetry.asStateFlow()

    private val _systemMetrics = MutableStateFlow<SystemMetrics?>(null)
    val systemMetrics = _systemMetrics.asStateFlow()

    private val _terminalLogs = MutableStateFlow<List<String>>(emptyList())
    val terminalLogs = _terminalLogs.asStateFlow()

    // Lista y selección de monitores desde Rust FFI (Hyprland + Niri + wlr-randr)
    private val _availableMonitors = MutableStateFlow<List<String>>(emptyList())
    val availableMonitors = _availableMonitors.asStateFlow()

    private val _selectedMonitor = MutableStateFlow<String?>(null)
    val selectedMonitor = _selectedMonitor.asStateFlow()

    // Gestión de Dispositivos persistidos con Room
    val savedDevices: StateFlow<List<DeviceEntity>> = deviceDao.getAllDevices()
        .stateIn(
            scope = viewModelScope,
            started = SharingStarted.WhileSubscribed(5000),
            initialValue = emptyList()
        )

    fun addDevice(profile: ServerProfile) {
        viewModelScope.launch(Dispatchers.IO) {
            deviceDao.insertDevice(DeviceEntity.fromServerProfile(profile))
        }
    }

    fun deleteDevice(device: DeviceEntity) {
        viewModelScope.launch(Dispatchers.IO) {
            deviceDao.deleteDevice(device)
        }
    }

    fun updateStreamTelemetry(telemetry: StreamTelemetry) {
        _streamTelemetry.value = telemetry
    }

    fun selectMonitor(monitorName: String) {
        _selectedMonitor.value = monitorName
        viewModelScope.launch(Dispatchers.IO) {
            try {
                inputClient?.sendMonitorSwitch(monitorName)
            } catch (e: Exception) {
                e.printStackTrace()
            }
        }
    }

    /**
     * Cierra la sesión activa destruyendo los clientes FFI y cancelando los Jobs.
     */
    fun disconnect() {
        videoJob?.cancel()
        metricsJob?.cancel()
        videoJob = null
        metricsJob = null

        videoClient?.destroy()
        inputClient?.destroy()
        videoClient = null
        inputClient = null

        _isConnected.value = false
        _activeHost.value = null
        _currentFrame.value = null
        _streamTelemetry.value = StreamTelemetry()
        _systemMetrics.value = null
        _availableMonitors.value = emptyList()
        _selectedMonitor.value = null
        _videoState.value = VideoState.Idle
    }

    /**
     * Inicia una conexión al servidor especificado.
     * Si ya hay una conexión activa, la destruye limpiamente para evitar fugas de memoria.
     */
    fun connectToServer(profile: ServerProfile) {
        val sanitizedProfile = ServerProfile(
            host = profile.host.trim(),
            port = profile.port,
            username = profile.username.trim(),
            password = profile.password?.trim()?.ifBlank { null }
        )

        disconnect()
        _activeHost.value = sanitizedProfile.host
        _videoState.value = VideoState.Loading

        viewModelScope.launch(Dispatchers.IO) {
            try {
                val newVideoClient = MolexVideoClient(sanitizedProfile)
                val newInputClient = MolexInputClient(sanitizedProfile.host)

                videoClient = newVideoClient
                inputClient = newInputClient

                _isConnected.value = true

                val monitors = newVideoClient.getMonitors()
                _availableMonitors.value = monitors
                _selectedMonitor.value = monitors.firstOrNull()

                startMetricsLoop()
            } catch (e: Exception) {
                e.printStackTrace()
                _isConnected.value = false
                _videoState.value = VideoState.Error(e.localizedMessage ?: "Conexión perdida")
            }
        }
    }

    private fun startMetricsLoop() {
        metricsJob = viewModelScope.launch(Dispatchers.IO) {
            while (isActive) {
                try {
                    val rawMetrics = videoClient?.getSystemMetrics()
                    if (rawMetrics != null) {
                        _systemMetrics.value = SystemMetrics(
                            osInfo = rawMetrics.osInfo.stripAnsiCodes(),
                            ramUsage = rawMetrics.ramUsage.stripAnsiCodes(),
                            cpuLoad = rawMetrics.cpuLoad.stripAnsiCodes(),
                            gpuInfo = rawMetrics.gpuInfo.stripAnsiCodes(),
                            networkStatus = rawMetrics.networkStatus.stripAnsiCodes()
                        )
                    }
                } catch (e: Exception) {
                    if (e is kotlinx.coroutines.CancellationException) throw e
                    e.printStackTrace()
                    _systemMetrics.value = SystemMetrics(
                        osInfo = "ERROR DE CONEXIÓN",
                        ramUsage = e.localizedMessage ?: "Unknown",
                        cpuLoad = "Revisa Logcat",
                        gpuInfo = "Fallo FFI",
                        networkStatus = "Desconectado"
                    )
                }
                delay(1000L)
            }
        }
    }

    fun sendCommandToSsh(cmd: String) {
        val trimmedCmd = cmd.trim()
        if (trimmedCmd.isBlank()) return

        if (videoClient == null) {
            _terminalLogs.value = _terminalLogs.value + "> $trimmedCmd" + "Error: Not connected to any device. Please go to 'Devices' tab."
            return
        }

        viewModelScope.launch(Dispatchers.IO) {
            _terminalLogs.value = _terminalLogs.value + "> $trimmedCmd"
            try {
                val response = videoClient?.executeCommand(trimmedCmd)
                val output = response?.stripAnsiCodes()
                if (output != null) {
                    _terminalLogs.value = _terminalLogs.value + output
                }
            } catch (e: Exception) {
                _terminalLogs.value = _terminalLogs.value + "Error: ${e.localizedMessage ?: "Command failed"}"
            }
        }
    }

    fun onMouseMove(xPercent: Float, yPercent: Float) {
        viewModelScope.launch(Dispatchers.IO) {
            try {
                inputClient?.sendMouseMove(xPercent, yPercent)
            } catch (e: Exception) {
                e.printStackTrace()
            }
        }
    }

    fun onMouseClick(xPercent: Float, yPercent: Float, isRightClick: Boolean = false) {
        viewModelScope.launch(Dispatchers.IO) {
            try {
                inputClient?.sendMouseClick(xPercent, yPercent, isRightClick)
            } catch (e: Exception) {
                e.printStackTrace()
            }
        }
    }

    fun sendKeyTap(linuxKeyCode: Int, withShift: Boolean = false, withCtrl: Boolean = false) {
        viewModelScope.launch(Dispatchers.IO) {
            try {
                val client = inputClient ?: return@launch
                if (withCtrl) {
                    client.sendKeyEvent(29u, 1) // KEY_LEFTCTRL
                    delay(8)
                }
                if (withShift) {
                    client.sendKeyEvent(42u, 1) // KEY_LEFTSHIFT
                    delay(8)
                }
                client.sendKeyEvent(linuxKeyCode.toUShort(), 1)
                delay(16)
                client.sendKeyEvent(linuxKeyCode.toUShort(), 0)
                if (withShift) {
                    delay(8)
                    client.sendKeyEvent(42u, 0)
                }
                if (withCtrl) {
                    delay(8)
                    client.sendKeyEvent(29u, 0)
                }
            } catch (e: Exception) {
                e.printStackTrace()
            }
        }
    }

    fun sendTextToRemote(text: String) {
        if (text.isEmpty()) return
        viewModelScope.launch(Dispatchers.IO) {
            val client = inputClient ?: return@launch
            for (ch in text) {
                val mapping = charToLinuxKey(ch) ?: continue
                val (code, shift) = mapping
                try {
                    if (shift) {
                        client.sendKeyEvent(42u, 1)
                        delay(6)
                    }
                    client.sendKeyEvent(code.toUShort(), 1)
                    delay(12)
                    client.sendKeyEvent(code.toUShort(), 0)
                    if (shift) {
                        delay(6)
                        client.sendKeyEvent(42u, 0)
                    }
                    delay(10)
                } catch (_: Exception) {
                }
            }
        }
    }

    private fun charToLinuxKey(ch: Char): Pair<Int, Boolean>? = when (ch) {
        'a' -> 30 to false; 'A' -> 30 to true
        'b' -> 48 to false; 'B' -> 48 to true
        'c' -> 46 to false; 'C' -> 46 to true
        'd' -> 32 to false; 'D' -> 32 to true
        'e' -> 18 to false; 'E' -> 18 to true
        'f' -> 33 to false; 'F' -> 33 to true
        'g' -> 34 to false; 'G' -> 34 to true
        'h' -> 35 to false; 'H' -> 35 to true
        'i' -> 23 to false; 'I' -> 23 to true
        'j' -> 36 to false; 'J' -> 36 to true
        'k' -> 37 to false; 'K' -> 37 to true
        'l' -> 38 to false; 'L' -> 38 to true
        'm' -> 50 to false; 'M' -> 50 to true
        'n' -> 49 to false; 'N' -> 49 to true
        'o' -> 24 to false; 'O' -> 24 to true
        'p' -> 25 to false; 'P' -> 25 to true
        'q' -> 16 to false; 'Q' -> 16 to true
        'r' -> 19 to false; 'R' -> 19 to true
        's' -> 31 to false; 'S' -> 31 to true
        't' -> 20 to false; 'T' -> 20 to true
        'u' -> 22 to false; 'U' -> 22 to true
        'v' -> 47 to false; 'V' -> 47 to true
        'w' -> 17 to false; 'W' -> 17 to true
        'x' -> 45 to false; 'X' -> 45 to true
        'y' -> 21 to false; 'Y' -> 21 to true
        'z' -> 44 to false; 'Z' -> 44 to true
        '1' -> 2 to false; '!' -> 2 to true
        '2' -> 3 to false; '@' -> 3 to true
        '3' -> 4 to false; '#' -> 4 to true
        '4' -> 5 to false; '$' -> 5 to true
        '5' -> 6 to false; '%' -> 6 to true
        '6' -> 7 to false; '^' -> 7 to true
        '7' -> 8 to false; '&' -> 8 to true
        '8' -> 9 to false; '*' -> 9 to true
        '9' -> 10 to false; '(' -> 10 to true
        '0' -> 11 to false; ')' -> 11 to true
        '-' -> 12 to false; '_' -> 12 to true
        '=' -> 13 to false; '+' -> 13 to true
        '[' -> 26 to false; '{' -> 26 to true
        ']' -> 27 to false; '}' -> 27 to true
        ';' -> 39 to false; ':' -> 39 to true
        '\'' -> 40 to false; '"' -> 40 to true
        '`' -> 41 to false; '~' -> 41 to true
        '\\' -> 43 to false; '|' -> 43 to true
        ',' -> 51 to false; '<' -> 51 to true
        '.' -> 52 to false; '>' -> 52 to true
        '/' -> 53 to false; '?' -> 53 to true
        ' ' -> 57 to false
        '\n' -> 28 to false
        '\t' -> 15 to false
        else -> null
    }

    override fun onCleared() {
        super.onCleared()
        disconnect()
    }
}
