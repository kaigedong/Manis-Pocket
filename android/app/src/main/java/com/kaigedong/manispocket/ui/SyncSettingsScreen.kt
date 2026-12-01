package com.kaigedong.manispocket.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Chat
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.kaigedong.manispocket.HistoryViewModel
import com.kaigedong.manispocket.PairedPeerInfo
import com.kaigedong.manispocket.shortPeerId

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
fun SyncSettingsScreen(
    viewModel: HistoryViewModel,
    onOpenChatTab: () -> Unit = {},
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val currentDeviceName by viewModel.deviceName.collectAsState()
    var deviceName by remember(currentDeviceName) { mutableStateOf(currentDeviceName) }
    var manualAddress by remember { mutableStateOf("") }
    var showPairingDialog by remember { mutableStateOf(false) }
    var showLogs by remember { mutableStateOf(false) }
    var connectionStatus by remember { mutableStateOf<String?>(null) }

    val syncEnabled by viewModel.syncEnabled.collectAsState()
    val peers by viewModel.peers.collectAsState()
    val paired by viewModel.pairedPeers.collectAsState()
    val pairingRequest by viewModel.pairingRequest.collectAsState()
    val syncError by viewModel.syncError.collectAsState()
    val statusHint by viewModel.statusHint.collectAsState()

    val pairedIds = remember(paired) { paired.map { it.peerId }.toSet() }
    val discoveredUnpaired = remember(peers, pairedIds) { peers.filter { it.peerId !in pairedIds } }

    LaunchedEffect(pairingRequest) {
        if (pairingRequest != null) showPairingDialog = true
    }

    LaunchedEffect(syncError) {
        syncError?.let {
            connectionStatus = it
            viewModel.clearError()
        }
    }

    LaunchedEffect(statusHint) {
        statusHint?.let {
            connectionStatus = it
        }
    }

    if (showLogs) {
        LogScreen(onBack = { showLogs = false })
        return
    }

    if (showPairingDialog && pairingRequest != null) {
        AlertDialog(
            onDismissRequest = {
                showPairingDialog = false
                viewModel.dismissPairingRequest()
            },
            title = { Text("配对设备 / 添加好友") },
            text = {
                Column {
                    Text("正在与「${pairingRequest!!.displayName}」配对，请在两台设备上核对验证码：")
                    Spacer(modifier = Modifier.height(8.dp))
                    Text(
                        "PIN: ${pairingRequest!!.pin}",
                        style = MaterialTheme.typography.headlineSmall,
                        fontWeight = FontWeight.Bold,
                    )
                }
            },
            confirmButton = {
                TextButton(onClick = {
                    viewModel.acceptPairing(pairingRequest!!.peerId, pairingRequest!!.pin)
                    showPairingDialog = false
                    connectionStatus = "已确认配对，等待对端响应…"
                }) { Text("确认配对") }
            },
            dismissButton = {
                TextButton(onClick = {
                    viewModel.rejectPairing(pairingRequest!!.peerId)
                    showPairingDialog = false
                }) { Text("拒绝") }
            },
        )
    }

    Scaffold(
        modifier = modifier,
        topBar = {
            TopAppBar(
                title = { Text("设备与多网卡直连") },
                actions = {
                    IconButton(onClick = { viewModel.refreshDiscovery() }, enabled = syncEnabled) {
                        Icon(Icons.Filled.Refresh, "刷新附近设备")
                    }
                    IconButton(onClick = { showLogs = true }) {
                        Icon(Icons.Filled.BugReport, "日志")
                    }
                },
            )
        },
    ) { padding ->
        LazyColumn(
            modifier =
                Modifier
                    .fillMaxSize()
                    .padding(padding)
                    .padding(horizontal = 16.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            // ── Enable Sync & Identity ──────────────────────────
            item {
                Card(modifier = Modifier.fillMaxWidth()) {
                    Column(
                        modifier = Modifier.fillMaxWidth().padding(14.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text("P2P 多端互联", style = MaterialTheme.typography.titleMedium)
                                Text(
                                    if (syncEnabled) "运行中 · 支持多网卡自动切换（无中转服务器）" else "已关闭",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                            Switch(
                                checked = syncEnabled,
                                onCheckedChange = { enabled ->
                                    if (enabled) {
                                        viewModel.startSync(deviceName)
                                        connectionStatus = "正在启动 P2P 引擎…"
                                    } else {
                                        viewModel.stopSync()
                                        connectionStatus = null
                                    }
                                },
                            )
                        }
                        OutlinedTextField(
                            value = deviceName,
                            onValueChange = { deviceName = it },
                            label = { Text("本机名称") },
                            modifier = Modifier.fillMaxWidth(),
                            singleLine = true,
                        )
                    }
                }
            }

            if (!connectionStatus.isNullOrBlank()) {
                item {
                    Card(
                        colors =
                            CardDefaults.cardColors(
                                containerColor = MaterialTheme.colorScheme.secondaryContainer,
                            ),
                    ) {
                        Text(
                            text = connectionStatus!!,
                            style = MaterialTheme.typography.bodySmall,
                            modifier = Modifier.padding(12.dp),
                        )
                    }
                }
            }

            // ── Add Device / Friend by IP (LAN / ZeroTier) ──────
            item {
                Text(
                    "添加设备 / 好友（支持 LAN / ZeroTier IP）",
                    style = MaterialTheme.typography.titleSmall,
                    fontWeight = FontWeight.SemiBold,
                )
                Spacer(modifier = Modifier.height(6.dp))
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    OutlinedTextField(
                        value = manualAddress,
                        onValueChange = { manualAddress = it },
                        placeholder = { Text("如 192.168.3.12 或 10.147.20.140") },
                        modifier = Modifier.weight(1f),
                        singleLine = true,
                        enabled = syncEnabled,
                    )
                    Button(
                        onClick = {
                            viewModel.addPeerAddress(manualAddress)
                            manualAddress = ""
                        },
                        enabled = syncEnabled && manualAddress.isNotBlank(),
                    ) { Text("添加直连") }
                }
            }

            // ── Paired Devices & Friends (Bluetooth-style) ──────
            item {
                Text(
                    "已配对设备与好友 · 蓝牙式连接管理",
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.SemiBold,
                )
            }
            if (paired.isEmpty()) {
                item {
                    Text(
                        "暂无已配对设备。开启 P2P 后会自动发现局域网设备，或输入 ZeroTier/局域网 IP 直连添加。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            } else {
                items(paired, key = { it.peerId }) { peer ->
                    PairedPeerBluetoothCard(
                        peer = peer,
                        syncEnabled = syncEnabled,
                        onConnect = { viewModel.connectPeer(peer.peerId) },
                        onDisconnect = { viewModel.disconnectPeer(peer.peerId) },
                        onToggleAutoConnect = { viewModel.togglePeerAutoConnect(peer.peerId, peer.autoConnect) },
                        onToggleTrustTier = { viewModel.togglePeerTrustTier(peer.peerId, peer.trustTier) },
                        onOpenDm = {
                            viewModel.openDmWithPeer(peer.peerId, peer.displayName, onOpened = onOpenChatTab)
                        },
                        onRequestScreen = { viewModel.requestScreenShare(peer) },
                        onDelete = { viewModel.unpair(peer.peerId) },
                    )
                }
            }

            // ── Nearby Discovered Unpaired Peers ────────────────
            item {
                Text(
                    "附近发现",
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.SemiBold,
                )
            }
            if (discoveredUnpaired.isEmpty()) {
                item {
                    Text(
                        if (syncEnabled) "正在监听局域网 mDNS 与手动直连…" else "开启 P2P 后可发现附近设备",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            } else {
                items(discoveredUnpaired, key = { it.peerId }) { peer ->
                    Card(modifier = Modifier.fillMaxWidth()) {
                        Row(
                            modifier = Modifier.fillMaxWidth().padding(12.dp),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text(
                                    peer.displayName.ifBlank { shortPeerId(peer.peerId) },
                                    fontWeight = FontWeight.Medium,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                Text(
                                    shortPeerId(peer.peerId),
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                            Button(
                                onClick = { viewModel.requestPairing(peer.peerId) },
                                enabled = syncEnabled,
                            ) { Text("配对") }
                        }
                    }
                }
            }

            item { Spacer(modifier = Modifier.height(24.dp)) }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun PairedPeerBluetoothCard(
    peer: PairedPeerInfo,
    syncEnabled: Boolean,
    onConnect: () -> Unit,
    onDisconnect: () -> Unit,
    onToggleAutoConnect: () -> Unit,
    onToggleTrustTier: () -> Unit,
    onOpenDm: () -> Unit,
    onRequestScreen: () -> Unit,
    onDelete: () -> Unit,
) {
    val knownHosts = remember(peer.lastGoodAddr, peer.addresses) { peer.knownHosts() }

    Card(modifier = Modifier.fillMaxWidth()) {
        Column(
            modifier = Modifier.fillMaxWidth().padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            // Row 1: Identity + status + primary Bluetooth Connect / Disconnect button
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Box(
                            modifier =
                                Modifier
                                    .size(8.dp)
                                    .background(
                                        if (peer.isOnline) Color(0xFF22C55E) else Color.Gray,
                                        CircleShape,
                                    ),
                        )
                        Text(
                            text = peer.displayName,
                            fontWeight = FontWeight.SemiBold,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    Text(
                        text = peer.detailLine(),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    if (knownHosts.size > 1) {
                        Text(
                            text = "多网卡路由：${knownHosts.joinToString(" · ")}",
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }

                if (peer.isOnline) {
                    OutlinedButton(
                        onClick = onDisconnect,
                        enabled = syncEnabled,
                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 4.dp),
                    ) {
                        Text("断开")
                    }
                } else {
                    Button(
                        onClick = onConnect,
                        enabled = syncEnabled,
                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 4.dp),
                    ) {
                        Text("连接")
                    }
                }
            }

            // Row 2: Bluetooth Auto-Connect, Trust Tier (SelfDevice/Friend), Chat, Screen, Delete
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                FilterChip(
                    selected = peer.autoConnect,
                    onClick = onToggleAutoConnect,
                    label = { Text(if (peer.autoConnect) "自动连: 开" else "自动连: 关") },
                )
                AssistChip(
                    onClick = onToggleTrustTier,
                    label = { Text(peer.trustLabel) },
                )
                AssistChip(
                    onClick = onOpenDm,
                    leadingIcon = {
                        Icon(
                            Icons.AutoMirrored.Filled.Chat,
                            contentDescription = null,
                            modifier = Modifier.size(16.dp),
                        )
                    },
                    label = { Text("对话") },
                )
                if (peer.isSelfDevice && peer.isOnline) {
                    AssistChip(
                        onClick = onRequestScreen,
                        leadingIcon = {
                            Icon(
                                Icons.Filled.DesktopWindows,
                                contentDescription = null,
                                modifier = Modifier.size(16.dp),
                            )
                        },
                        label = { Text("直连屏幕") },
                    )
                }
                AssistChip(
                    onClick = onDelete,
                    leadingIcon = {
                        Icon(
                            Icons.Filled.Delete,
                            contentDescription = null,
                            modifier = Modifier.size(16.dp),
                            tint = MaterialTheme.colorScheme.error,
                        )
                    },
                    label = { Text("删除", color = MaterialTheme.colorScheme.error) },
                )
            }
        }
    }
}
