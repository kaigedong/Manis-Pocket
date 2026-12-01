package com.kaigedong.manispocket.ui

import android.graphics.BitmapFactory
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Pause
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import com.kaigedong.manispocket.ScreenShareSession
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.withContext
import java.net.HttpURLConnection
import java.net.URL

/**
 * Full-screen serverless direct P2P screen viewer for Android.
 *
 * Fetches JPEG frames directly from the remote host's embedded HTTP endpoint
 * (`/screen/<session_id>/<token>/frame.jpg`) with automatic multi-NIC failover
 * (e.g., LAN `192.168.*` -> ZeroTier `10.147.*`) and zero intermediate servers.
 */
@Composable
fun ScreenViewerDialog(
    session: ScreenShareSession,
    onDisconnect: () -> Unit,
) {
    var frameBitmap by remember(session.sessionId) { mutableStateOf<ImageBitmap?>(null) }
    var paused by remember(session.sessionId) { mutableStateOf(false) }
    var activeHost by remember(session.sessionId) { mutableStateOf(extractUrlHost(session.urls.firstOrNull())) }
    var resolution by remember(session.sessionId) { mutableStateOf("") }
    var latencyMs by remember(session.sessionId) { mutableLongStateOf(0L) }
    var statusText by remember(session.sessionId) { mutableStateOf("正在直连对端屏幕（无中转服务器）…") }
    var stoppedReason by remember(session.sessionId) { mutableStateOf<String?>(null) }

    var zoom by remember(session.sessionId) { mutableFloatStateOf(1f) }
    var panOffset by remember(session.sessionId) { mutableStateOf(Offset.Zero) }

    LaunchedEffect(session.sessionId, session.urls) {
        val frameIntervalMs = (1000L / session.fps.coerceIn(1, 15)).coerceAtLeast(66L)
        var activeIdx = 0
        var consecutiveFailures = 0

        withContext(Dispatchers.IO) {
            while (isActive && stoppedReason == null) {
                if (paused) {
                    delay(120L)
                    continue
                }
                val urlStr = session.urls.getOrNull(activeIdx) ?: break
                val started = System.currentTimeMillis()
                try {
                    val conn =
                        (URL(urlStr).openConnection() as HttpURLConnection).apply {
                            connectTimeout = 1500
                            readTimeout = 2500
                            requestMethod = "GET"
                            useCaches = false
                        }
                    val code = conn.responseCode
                    if (code == 410 || code == 403) {
                        conn.disconnect()
                        withContext(Dispatchers.Main) {
                            stoppedReason = "屏幕共享会话已由对端结束或令牌已失效"
                        }
                        break
                    }
                    if (code == 200) {
                        val bytes = conn.inputStream.use { it.readBytes() }
                        conn.disconnect()
                        val bmp = BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
                        if (bmp != null) {
                            val img = bmp.asImageBitmap()
                            val elapsed = System.currentTimeMillis() - started
                            val host = extractUrlHost(urlStr)
                            consecutiveFailures = 0
                            withContext(Dispatchers.Main) {
                                frameBitmap = img
                                activeHost = host
                                resolution = "${bmp.width}×${bmp.height}"
                                latencyMs = elapsed
                                statusText = ""
                            }
                        }
                    } else {
                        conn.disconnect()
                        consecutiveFailures++
                        withContext(Dispatchers.Main) {
                            statusText = "对端屏幕采集暂不可用 (HTTP $code)，重试中…"
                        }
                        delay(450L)
                    }
                } catch (_: Exception) {
                    consecutiveFailures++
                    if (session.urls.size > 1) {
                        activeIdx = (activeIdx + 1) % session.urls.size
                        val nextHost = extractUrlHost(session.urls[activeIdx])
                        withContext(Dispatchers.Main) {
                            statusText = "当前网卡不通，自动切换下一网卡：$nextHost…"
                        }
                    } else {
                        withContext(Dispatchers.Main) {
                            statusText = "直连超时，重试中…（第 $consecutiveFailures 次）"
                        }
                    }
                    delay(300L)
                }

                val elapsed = System.currentTimeMillis() - started
                if (elapsed < frameIntervalMs) {
                    delay(frameIntervalMs - elapsed)
                }
            }
        }
    }

    Dialog(
        onDismissRequest = onDisconnect,
        properties = DialogProperties(usePlatformDefaultWidth = false),
    ) {
        Column(
            modifier =
                Modifier
                    .fillMaxSize()
                    .background(Color(0xFF111215)),
        ) {
            // Top bar
            Row(
                modifier =
                    Modifier
                        .fillMaxWidth()
                        .background(Color(0xFF1B1D22))
                        .statusBarsPadding()
                        .padding(horizontal = 12.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Row(
                    modifier = Modifier.weight(1f),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Box(
                        modifier =
                            Modifier
                                .size(8.dp)
                                .background(
                                    if (stoppedReason != null) Color(0xFFEF4444) else Color(0xFF22C55E),
                                    CircleShape,
                                ),
                    )
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = "${session.hostName} · P2P 屏幕直连",
                            color = Color.White,
                            style = MaterialTheme.typography.titleSmall,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                        val meta =
                            buildString {
                                append("网卡 ")
                                append(activeHost.ifEmpty { "直连" })
                                if (resolution.isNotEmpty()) append(" · $resolution")
                                if (latencyMs > 0) append(" · ${latencyMs}ms")
                                if (paused) append(" · 已暂停")
                            }
                        Text(
                            text = meta,
                            color = Color.White.copy(alpha = 0.7f),
                            style = MaterialTheme.typography.bodySmall,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }

                Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                    IconButton(onClick = { paused = !paused }) {
                        Icon(
                            imageVector = if (paused) Icons.Filled.PlayArrow else Icons.Filled.Pause,
                            contentDescription = if (paused) "继续" else "暂停",
                            tint = Color.White,
                        )
                    }
                    Button(
                        onClick = onDisconnect,
                        colors = ButtonDefaults.buttonColors(containerColor = Color(0xFFEF4444)),
                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                    ) {
                        Icon(Icons.Filled.Close, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(modifier = Modifier.width(4.dp))
                        Text("断开", style = MaterialTheme.typography.labelMedium)
                    }
                }
            }

            // Viewport with pinch-to-zoom and pan
            Box(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .pointerInput(session.sessionId) {
                            detectTransformGestures { _, pan, gestureZoom, _ ->
                                val nextZoom = (zoom * gestureZoom).coerceIn(1f, 4f)
                                zoom = nextZoom
                                panOffset = if (nextZoom <= 1.01f) Offset.Zero else panOffset + pan
                            }
                        },
                contentAlignment = Alignment.Center,
            ) {
                val frame = frameBitmap
                if (frame != null) {
                    Image(
                        bitmap = frame,
                        contentDescription = "远程屏幕",
                        contentScale = ContentScale.Fit,
                        modifier =
                            Modifier
                                .fillMaxSize()
                                .graphicsLayer(
                                    scaleX = zoom,
                                    scaleY = zoom,
                                    translationX = panOffset.x,
                                    translationY = panOffset.y,
                                ),
                    )
                } else {
                    Column(
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                        modifier = Modifier.padding(24.dp),
                    ) {
                        if (stoppedReason == null) {
                            CircularProgressIndicator(color = Color.White)
                        }
                        Text(
                            text = stoppedReason ?: statusText,
                            color = Color.White.copy(alpha = 0.85f),
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                }

                val banner = stoppedReason ?: statusText.takeIf { it.isNotEmpty() && frame != null }
                if (banner != null) {
                    Surface(
                        color = Color.Black.copy(alpha = 0.72f),
                        shape = MaterialTheme.shapes.small,
                        modifier =
                            Modifier
                                .align(Alignment.BottomCenter)
                                .padding(16.dp),
                    ) {
                        Text(
                            text = banner,
                            color = Color.White,
                            style = MaterialTheme.typography.bodySmall,
                            modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                        )
                    }
                }
            }
        }
    }
}

private fun extractUrlHost(url: String?): String {
    if (url.isNullOrBlank()) return ""
    val rest = url.removePrefix("http://").removePrefix("https://")
    val authority = rest.substringBefore('/')
    return authority.substringBefore(':').trim()
}
