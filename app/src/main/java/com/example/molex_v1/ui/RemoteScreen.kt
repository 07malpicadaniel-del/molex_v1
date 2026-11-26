package com.example.molex_v1.ui

import android.app.Activity
import android.content.pm.ActivityInfo
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.ArrowDropDown
import androidx.compose.material.icons.filled.Keyboard
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.LockOpen
import androidx.compose.material.icons.filled.Menu
import androidx.compose.material.icons.filled.PowerSettingsNew
import androidx.compose.material.icons.filled.Tv
import androidx.compose.material.icons.filled.Warning
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.example.molex_v1.MolexViewModel
import com.example.molex_v1.VideoState
import com.example.molex_v1.utils.H264StreamDecoder
import kotlinx.coroutines.isActive

@Composable
fun RemoteScreen(
    viewModel: MolexViewModel,
    onNavigateToDevices: () -> Unit = {}
) {
    val videoState by viewModel.videoState.collectAsStateWithLifecycle()
    val availableMonitors by viewModel.availableMonitors.collectAsStateWithLifecycle()
    val selectedMonitor by viewModel.selectedMonitor.collectAsStateWithLifecycle()
    val telemetry by viewModel.streamTelemetry.collectAsStateWithLifecycle()

    var showOverlayControls by remember { mutableStateOf(false) }
    var monitorMenuExpanded by remember { mutableStateOf(false) }
    var showKeyboardBar by remember { mutableStateOf(false) }
    var keyboardInput by remember { mutableStateOf("") }

    // Lock screen orientation to Landscape while on RemoteScreen
    val context = LocalContext.current
    DisposableEffect(Unit) {
        val activity = context as? Activity
        val originalOrientation = activity?.requestedOrientation
        activity?.requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE
        onDispose {
            activity?.requestedOrientation = originalOrientation ?: ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        }
    }

    if (videoState is VideoState.Error) {
        val errorMessage = (videoState as VideoState.Error).message
        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(Color(0xFF2B0000))
                .padding(24.dp),
            contentAlignment = Alignment.Center
        ) {
            Column(
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.Center
            ) {
                Icon(
                    imageVector = Icons.Default.Warning,
                    contentDescription = "Error de Conexión",
                    tint = Color(0xFFFF5252),
                    modifier = Modifier.size(64.dp)
                )
                Spacer(modifier = Modifier.height(16.dp))
                Text(
                    text = errorMessage,
                    style = MaterialTheme.typography.headlineSmall,
                    color = Color.White,
                    fontWeight = FontWeight.Bold,
                    textAlign = TextAlign.Center
                )
                Spacer(modifier = Modifier.height(24.dp))
                Button(
                    onClick = {
                        viewModel.disconnect()
                        onNavigateToDevices()
                    },
                    colors = ButtonDefaults.buttonColors(
                        containerColor = MaterialTheme.colorScheme.primary,
                        contentColor = MaterialTheme.colorScheme.onPrimary
                    )
                ) {
                    Icon(
                        imageVector = Icons.AutoMirrored.Filled.ArrowBack,
                        contentDescription = null,
                        modifier = Modifier.size(18.dp)
                    )
                    Spacer(modifier = Modifier.width(8.dp))
                    Text("Volver a Dispositivos")
                }
            }
        }
    } else {
        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(Color.Black)
        ) {
            var currentSurface by remember { mutableStateOf<android.view.Surface?>(null) }
            var currentHolder by remember { mutableStateOf<android.view.SurfaceHolder?>(null) }
            val host by viewModel.activeHost.collectAsStateWithLifecycle()

            LaunchedEffect(telemetry.width, telemetry.height, currentHolder) {
                val holder = currentHolder
                if (holder != null && telemetry.width > 0 && telemetry.height > 0) {
                    holder.setFixedSize(telemetry.width, telemetry.height)
                }
            }

            LaunchedEffect(host, currentSurface) {
                val targetHost = host
                val surface = currentSurface
                if (!targetHost.isNullOrBlank() && surface != null && surface.isValid) {
                    while (isActive && surface.isValid) {
                        val decoder = H264StreamDecoder(
                            surface = surface,
                            onTelemetry = { stats -> viewModel.updateStreamTelemetry(stats) }
                        )
                        val hadConnection = try {
                            decoder.start(targetHost, 9091)
                        } finally {
                            decoder.stop()
                        }
                        if (!isActive || !surface.isValid) break
                        // Reconexión casi instantánea (250ms) al cambiar monitor; backoff suave si falló red
                        kotlinx.coroutines.delay(if (hadConnection) 250L else 1500L)
                    }
                }
            }

            val videoWidth = telemetry.width.coerceAtLeast(1).toFloat()
            val videoHeight = telemetry.height.coerceAtLeast(1).toFloat()

            AndroidView(
                factory = { ctx ->
                    android.view.SurfaceView(ctx).apply {
                        setZOrderMediaOverlay(true)
                        holder.setFixedSize(telemetry.width, telemetry.height)
                        holder.addCallback(object : android.view.SurfaceHolder.Callback {
                            override fun surfaceCreated(holder: android.view.SurfaceHolder) {
                                currentHolder = holder
                                currentSurface = holder.surface
                            }

                            override fun surfaceChanged(
                                holder: android.view.SurfaceHolder,
                                format: Int,
                                width: Int,
                                height: Int
                            ) {
                                currentHolder = holder
                            }

                            override fun surfaceDestroyed(holder: android.view.SurfaceHolder) {
                                currentSurface = null
                                currentHolder = null
                            }
                        })
                    }
                },
                modifier = Modifier
                    .fillMaxSize()
                    .pointerInput(videoWidth, videoHeight) {
                        detectDragGestures { change, _ ->
                            val mapped = calculateMappedCoordinates(
                                touchX = change.position.x,
                                touchY = change.position.y,
                                containerWidth = size.width.toFloat(),
                                containerHeight = size.height.toFloat(),
                                imageWidth = videoWidth,
                                imageHeight = videoHeight
                            )
                            if (mapped != null) {
                                change.consume()
                                viewModel.onMouseMove(mapped.first, mapped.second)
                            }
                        }
                    }
                    .pointerInput(videoWidth, videoHeight) {
                        detectTapGestures(
                            onTap = { offset ->
                                val mapped = calculateMappedCoordinates(
                                    touchX = offset.x,
                                    touchY = offset.y,
                                    containerWidth = size.width.toFloat(),
                                    containerHeight = size.height.toFloat(),
                                    imageWidth = videoWidth,
                                    imageHeight = videoHeight
                                )
                                if (mapped != null) {
                                    viewModel.onMouseClick(mapped.first, mapped.second, isRightClick = false)
                                }
                            },
                            onLongPress = { offset ->
                                val mapped = calculateMappedCoordinates(
                                    touchX = offset.x,
                                    touchY = offset.y,
                                    containerWidth = size.width.toFloat(),
                                    containerHeight = size.height.toFloat(),
                                    imageWidth = videoWidth,
                                    imageHeight = videoHeight
                                )
                                if (mapped != null) {
                                    viewModel.onMouseClick(mapped.first, mapped.second, isRightClick = true)
                                }
                            }
                        )
                    }
            )

            // Monitor Selector Dropdown Menu (Top Center Overlay)
            Box(
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .padding(top = 12.dp)
            ) {
                Surface(
                    onClick = { monitorMenuExpanded = !monitorMenuExpanded },
                    color = Color.Black.copy(alpha = 0.65f),
                    contentColor = Color.White,
                    shape = MaterialTheme.shapes.small
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                        verticalAlignment = Alignment.CenterVertically
                    ) {
                        Icon(
                            imageVector = Icons.Default.Tv,
                            contentDescription = null,
                            modifier = Modifier.size(16.dp),
                            tint = MaterialTheme.colorScheme.primary
                        )
                        Spacer(modifier = Modifier.width(6.dp))
                        Text(
                            text = selectedMonitor ?: "Select Monitor",
                            style = MaterialTheme.typography.bodyMedium,
                            fontWeight = FontWeight.Medium
                        )
                        Spacer(modifier = Modifier.width(4.dp))
                        Icon(
                            imageVector = Icons.Default.ArrowDropDown,
                            contentDescription = "Select Monitor",
                            modifier = Modifier.size(18.dp)
                        )
                    }
                }

                DropdownMenu(
                    expanded = monitorMenuExpanded,
                    onDismissRequest = { monitorMenuExpanded = false },
                    modifier = Modifier.background(MaterialTheme.colorScheme.surfaceVariant)
                ) {
                    if (availableMonitors.isEmpty()) {
                        DropdownMenuItem(
                            text = { Text(text = "No monitors found") },
                            onClick = { monitorMenuExpanded = false }
                        )
                    } else {
                        availableMonitors.forEach { monitor ->
                            DropdownMenuItem(
                                text = {
                                    Text(
                                        text = monitor,
                                        fontWeight = if (monitor == selectedMonitor) FontWeight.Bold else FontWeight.Normal
                                    )
                                },
                                onClick = {
                                    viewModel.selectMonitor(monitor)
                                    monitorMenuExpanded = false
                                }
                            )
                        }
                    }
                }
            }

            // Live Encryption & FPS Telemetry Pill (Top Right Overlay)
            Surface(
                color = Color.Black.copy(alpha = 0.65f),
                contentColor = Color.White,
                shape = MaterialTheme.shapes.small,
                modifier = Modifier
                    .align(Alignment.TopEnd)
                    .padding(top = 12.dp, end = 12.dp)
            ) {
                Row(
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp)
                ) {
                    Icon(
                        imageVector = if (telemetry.encrypted) Icons.Default.Lock else Icons.Default.LockOpen,
                        contentDescription = if (telemetry.encrypted) "Cifrado TLS" else "Sin TLS",
                        tint = if (telemetry.encrypted) Color(0xFF4CAF50) else Color(0xFFFFB74D),
                        modifier = Modifier.size(14.dp)
                    )
                    val label = if (!telemetry.connected) {
                        "Conectando..."
                    } else {
                        val proto = when {
                            telemetry.protocol.contains("1.3") -> "TLS 1.3"
                            telemetry.encrypted -> telemetry.protocol.ifBlank { "TLS" }
                            else -> "TCP"
                        }
                        "$proto · ${telemetry.fps} FPS · ${telemetry.width}×${telemetry.height}"
                    }
                    Text(
                        text = label,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.Medium
                    )
                }
            }

            // Floating menu + keyboard buttons (top-left)
            Row(
                modifier = Modifier
                    .align(Alignment.TopStart)
                    .padding(12.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                SmallFloatingActionButton(
                    onClick = { showOverlayControls = !showOverlayControls },
                    containerColor = Color.Black.copy(alpha = 0.55f),
                    contentColor = Color.White
                ) {
                    Icon(Icons.Default.Menu, contentDescription = "Toggle Control Menu")
                }
                SmallFloatingActionButton(
                    onClick = { showKeyboardBar = !showKeyboardBar },
                    containerColor = if (showKeyboardBar) MaterialTheme.colorScheme.primary else Color.Black.copy(alpha = 0.55f),
                    contentColor = Color.White
                ) {
                    Icon(Icons.Default.Keyboard, contentDescription = "Toggle Remote Keyboard")
                }
            }

            // Quick Remote Keyboard Bar (Bottom Overlay)
            if (showKeyboardBar) {
                Surface(
                    color = Color.Black.copy(alpha = 0.85f),
                    contentColor = Color.White,
                    shape = MaterialTheme.shapes.medium,
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .fillMaxWidth()
                        .padding(horizontal = 16.dp, vertical = 10.dp)
                ) {
                    Column(modifier = Modifier.padding(10.dp)) {
                        Row(
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            OutlinedButton(
                                onClick = { viewModel.sendKeyTap(1) }, // KEY_ESC
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp)
                            ) { Text("Esc", fontSize = 12.sp) }
                            OutlinedButton(
                                onClick = { viewModel.sendKeyTap(15) }, // KEY_TAB
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp)
                            ) { Text("Tab", fontSize = 12.sp) }
                            OutlinedButton(
                                onClick = { viewModel.sendKeyTap(125) }, // KEY_LEFTMETA (Super)
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp)
                            ) { Text("Super", fontSize = 12.sp) }
                            OutlinedButton(
                                onClick = { viewModel.sendKeyTap(46, withCtrl = true) }, // Ctrl+C
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp)
                            ) { Text("Ctrl+C", fontSize = 12.sp) }
                            OutlinedButton(
                                onClick = { viewModel.sendKeyTap(14) }, // KEY_BACKSPACE
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp)
                            ) { Text("⌫", fontSize = 12.sp) }
                            OutlinedButton(
                                onClick = { viewModel.sendKeyTap(28) }, // KEY_ENTER
                                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp)
                            ) { Text("↵", fontSize = 12.sp) }
                        }
                        Spacer(modifier = Modifier.height(6.dp))
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp)
                        ) {
                            OutlinedTextField(
                                value = keyboardInput,
                                onValueChange = { keyboardInput = it },
                                placeholder = { Text("Escribe texto para enviar al PC...", fontSize = 13.sp) },
                                singleLine = true,
                                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                                keyboardActions = KeyboardActions(
                                    onSend = {
                                        if (keyboardInput.isNotEmpty()) {
                                            viewModel.sendTextToRemote(keyboardInput + "\n")
                                            keyboardInput = ""
                                        }
                                    }
                                ),
                                modifier = Modifier.weight(1f)
                            )
                            IconButton(
                                onClick = {
                                    if (keyboardInput.isNotEmpty()) {
                                        viewModel.sendTextToRemote(keyboardInput)
                                        keyboardInput = ""
                                    }
                                }
                            ) {
                                Icon(
                                    imageVector = Icons.AutoMirrored.Filled.Send,
                                    contentDescription = "Enviar texto",
                                    tint = MaterialTheme.colorScheme.primary
                                )
                            }
                        }
                    }
                }
            }

            // Overlay Navigation Rail / Sidebar Controls
            AnimatedVisibility(
                visible = showOverlayControls,
                enter = slideInHorizontally(initialOffsetX = { -it }),
                exit = slideOutHorizontally(targetOffsetX = { -it }),
                modifier = Modifier.align(Alignment.CenterStart)
            ) {
                Surface(
                    color = Color.Black.copy(alpha = 0.85f),
                    contentColor = Color.White,
                    modifier = Modifier
                        .fillMaxHeight()
                        .width(190.dp)
                        .padding(16.dp)
                ) {
                    Column(
                        verticalArrangement = Arrangement.spacedBy(16.dp),
                        horizontalAlignment = Alignment.Start
                    ) {
                        Text(
                            text = "Molex Remote",
                            style = MaterialTheme.typography.titleMedium,
                            color = MaterialTheme.colorScheme.primary
                        )
                        HorizontalDivider(color = Color.DarkGray)

                        Button(
                            onClick = { onNavigateToDevices() },
                            colors = ButtonDefaults.buttonColors(
                                containerColor = MaterialTheme.colorScheme.primary
                            ),
                            modifier = Modifier.fillMaxWidth()
                        ) {
                            Icon(
                                imageVector = Icons.AutoMirrored.Filled.ArrowBack,
                                contentDescription = null,
                                modifier = Modifier.size(18.dp)
                            )
                            Spacer(modifier = Modifier.width(8.dp))
                            Text("Devices")
                        }

                        Button(
                            onClick = {
                                viewModel.disconnect()
                                onNavigateToDevices()
                            },
                            colors = ButtonDefaults.buttonColors(
                                containerColor = MaterialTheme.colorScheme.error,
                                contentColor = MaterialTheme.colorScheme.onError
                            ),
                            modifier = Modifier.fillMaxWidth()
                        ) {
                            Icon(
                                imageVector = Icons.Default.PowerSettingsNew,
                                contentDescription = null,
                                modifier = Modifier.size(18.dp)
                            )
                            Spacer(modifier = Modifier.width(8.dp))
                            Text("Disconnect")
                        }
                    }
                }
            }
        }
    }
}

private fun calculateMappedCoordinates(
    touchX: Float,
    touchY: Float,
    containerWidth: Float,
    containerHeight: Float,
    imageWidth: Float,
    imageHeight: Float
): Pair<Float, Float>? {
    if (containerWidth == 0f || containerHeight == 0f || imageWidth == 0f || imageHeight == 0f) return null

    val containerRatio = containerWidth / containerHeight
    val imageRatio = imageWidth / imageHeight

    val visibleWidth: Float
    val visibleHeight: Float
    val offsetX: Float
    val offsetY: Float

    if (imageRatio > containerRatio) {
        visibleWidth = containerWidth
        visibleHeight = containerWidth / imageRatio
        offsetX = 0f
        offsetY = (containerHeight - visibleHeight) / 2f
    } else {
        visibleHeight = containerHeight
        visibleWidth = containerHeight * imageRatio
        offsetX = (containerWidth - visibleWidth) / 2f
        offsetY = 0f
    }

    if (touchX < offsetX || touchX > offsetX + visibleWidth ||
        touchY < offsetY || touchY > offsetY + visibleHeight
    ) {
        return null
    }

    val clampedX = ((touchX - offsetX) / visibleWidth).coerceIn(0f, 1f)
    val clampedY = ((touchY - offsetY) / visibleHeight).coerceIn(0f, 1f)

    return Pair(clampedX, clampedY)
}
