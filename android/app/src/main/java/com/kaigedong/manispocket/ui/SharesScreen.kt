package com.kaigedong.manispocket.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.widget.Toast
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.DesktopWindows
import androidx.compose.material.icons.filled.FolderShared
import androidx.compose.material.icons.filled.OpenInBrowser
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.kaigedong.manispocket.HistoryViewModel
import com.kaigedong.manispocket.formatByteSize

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun SharesScreen(
    viewModel: HistoryViewModel,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val pairedPeers by viewModel.pairedPeers.collectAsState()
    val fileShares by viewModel.fileShares.collectAsState()
    val statusHint by viewModel.statusHint.collectAsState()

    val selfDevices = pairedPeers.filter { it.isSelfDevice }

    LaunchedEffect(Unit) {
        viewModel.loadPairedPeers()
        viewModel.loadFileShares()
    }

    Scaffold(
        modifier = modifier,
        topBar = {
            TopAppBar(
                title = { Text("共享与直连屏幕") },
            )
        },
    ) { padding ->
        LazyColumn(
            modifier =
                Modifier
                    .fillMaxSize()
                    .padding(padding),
            contentPadding = PaddingValues(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            if (!statusHint.isNullOrBlank()) {
                item {
                    Card(
                        colors =
                            CardDefaults.cardColors(
                                containerColor = MaterialTheme.colorScheme.secondaryContainer,
                            ),
                    ) {
                        Text(
                            text = statusHint!!,
                            style = MaterialTheme.typography.bodySmall,
                            modifier = Modifier.padding(12.dp),
                        )
                    }
                }
            }

            // 1. Serverless Direct P2P Screen Sharing
            item {
                Text(
                    "无中转服务器 · P2P 屏幕共享",
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.SemiBold,
                )
                Text(
                    "直接通过已配对设备的 Ed25519 加密链路直连桌面，支持多网卡自动切换（LAN / ZeroTier）。仅限「自用设备」。",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            if (selfDevices.isEmpty()) {
                item {
                    Card(modifier = Modifier.fillMaxWidth()) {
                        Text(
                            "暂无已配对的自用设备。请先在「设备」页配对 Mac / Linux / Windows 电脑。",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.padding(14.dp),
                        )
                    }
                }
            } else {
                items(selfDevices, key = { "scr-${it.peerId}" }) { peer ->
                    Card(modifier = Modifier.fillMaxWidth()) {
                        Row(
                            modifier = Modifier.fillMaxWidth().padding(14.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Row(
                                modifier = Modifier.weight(1f),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                Icon(Icons.Filled.DesktopWindows, contentDescription = null)
                                Column(modifier = Modifier.weight(1f)) {
                                    Text(peer.displayName, fontWeight = FontWeight.Medium)
                                    Text(
                                        peer.detailLine(),
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                            }
                            Button(
                                onClick = { viewModel.requestScreenShare(peer) },
                                enabled = peer.isOnline,
                            ) {
                                Text("直连屏幕")
                            }
                        }
                    }
                }
            }

            // 2. Zero-download HTTP Range + WebDAV file shares
            item {
                Spacer(modifier = Modifier.height(6.dp))
                Text(
                    "免下载网络共享（HTTP / WebDAV）",
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.SemiBold,
                )
            }

            if (fileShares.isEmpty()) {
                item {
                    Card(modifier = Modifier.fillMaxWidth()) {
                        Text(
                            "暂无活跃文件共享。可在「对话」页点击分享图标发布本地文件，或接收来自电脑的共享卡片。",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.padding(14.dp),
                        )
                    }
                }
            } else {
                items(fileShares, key = { it.id }) { share ->
                    Card(modifier = Modifier.fillMaxWidth()) {
                        Column(
                            modifier = Modifier.fillMaxWidth().padding(14.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Icon(Icons.Filled.FolderShared, contentDescription = null)
                                Column(modifier = Modifier.weight(1f)) {
                                    Text(
                                        text = share.displayName,
                                        fontWeight = FontWeight.Medium,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    val meta =
                                        buildString {
                                            append(if (share.isLocal) "本机共享" else "来自 ${share.ownerName}")
                                            if (!share.isDir && share.sizeBytes > 0) {
                                                append(" · ${formatByteSize(share.sizeBytes)}")
                                            }
                                            append(" · ")
                                            append(if (share.isReadWrite) "可读写" else "只读")
                                            if (share.revoked) append(" · 已撤销")
                                        }
                                    Text(
                                        text = meta,
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            }

                            if (!share.revoked) {
                                Row(
                                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    val url = share.primaryUrl
                                    if (!url.isNullOrBlank()) {
                                        OutlinedButton(
                                            onClick = {
                                                try {
                                                    context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
                                                } catch (e: Exception) {
                                                    Toast.makeText(context, "打开失败：${e.message}", Toast.LENGTH_SHORT).show()
                                                }
                                            },
                                        ) {
                                            Icon(Icons.Filled.OpenInBrowser, contentDescription = null, modifier = Modifier.size(16.dp))
                                            Spacer(modifier = Modifier.width(4.dp))
                                            Text("直开")
                                        }
                                        IconButton(onClick = {
                                            val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                            cm.setPrimaryClip(ClipData.newPlainText("Manis Share", url))
                                            Toast.makeText(context, "已复制共享链接", Toast.LENGTH_SHORT).show()
                                        }) {
                                            Icon(Icons.Filled.ContentCopy, contentDescription = "复制链接")
                                        }
                                    }
                                    if (share.isLocal) {
                                        TextButton(onClick = {
                                            viewModel.toggleShareAccessMode(share.id, share.isReadWrite)
                                        }) {
                                            Text(if (share.isReadWrite) "改只读" else "改可写")
                                        }
                                        TextButton(
                                            onClick = { viewModel.revokeShare(share.id) },
                                            colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.error),
                                        ) {
                                            Text("撤销")
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
