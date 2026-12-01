package com.kaigedong.manispocket.ui

import android.content.Intent
import android.net.Uri
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.AttachFile
import androidx.compose.material.icons.filled.GroupAdd
import androidx.compose.material.icons.filled.Share
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.kaigedong.manispocket.ChatMessageItem
import com.kaigedong.manispocket.ConversationItem
import com.kaigedong.manispocket.HistoryViewModel
import com.kaigedong.manispocket.PairedPeerInfo
import com.kaigedong.manispocket.formatByteSize

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ChatScreen(
    viewModel: HistoryViewModel,
    modifier: Modifier = Modifier,
) {
    val conversations by viewModel.conversations.collectAsState()
    val activeConvId by viewModel.activeConversationId.collectAsState()
    val messages by viewModel.chatMessages.collectAsState()
    val pairedPeers by viewModel.pairedPeers.collectAsState()
    val fileShares by viewModel.fileShares.collectAsState()
    val statusHint by viewModel.statusHint.collectAsState()

    var showCreateGroup by remember { mutableStateOf(false) }

    LaunchedEffect(Unit) {
        viewModel.loadConversations()
        viewModel.loadPairedPeers()
        viewModel.loadFileShares()
    }

    val activeConversation = conversations.find { it.id == activeConvId }

    if (showCreateGroup) {
        CreateGroupDialog(
            pairedPeers = pairedPeers,
            onDismiss = { showCreateGroup = false },
            onCreate = { title, members ->
                viewModel.createGroup(title, members)
                showCreateGroup = false
            },
        )
    }

    if (activeConversation != null) {
        ChatDetailView(
            conversation = activeConversation,
            messages = messages,
            fileSharesById = fileShares.associateBy { it.id },
            statusHint = statusHint,
            onBack = { viewModel.selectConversation(null) },
            onSendText = { viewModel.sendChatText(activeConversation.id, it) },
            onSendFileUri = { uri, asShare, rw ->
                viewModel.sendChatFileUri(activeConversation.id, uri, asShare, rw)
            },
            modifier = modifier,
        )
    } else {
        Scaffold(
            modifier = modifier,
            topBar = {
                TopAppBar(
                    title = { Text("对话与群聊") },
                    actions = {
                        IconButton(
                            onClick = { showCreateGroup = true },
                            enabled = pairedPeers.isNotEmpty(),
                        ) {
                            Icon(Icons.Filled.GroupAdd, contentDescription = "拉群")
                        }
                    },
                )
            },
        ) { padding ->
            Column(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .padding(padding),
            ) {
                if (pairedPeers.isNotEmpty()) {
                    // Quick-start DM chips for paired devices & friends
                    LazyColumn(
                        modifier = Modifier.fillMaxSize(),
                        contentPadding = PaddingValues(16.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        if (conversations.isEmpty()) {
                            item {
                                Text(
                                    "点击已配对设备或好友即可开始加密 P2P 对话，或点击右上角发起群聊：",
                                    style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                            items(pairedPeers, key = { it.peerId }) { peer ->
                                Card(
                                    modifier =
                                        Modifier
                                            .fillMaxWidth()
                                            .clickable {
                                                viewModel.openDmWithPeer(peer.peerId, peer.displayName)
                                            },
                                ) {
                                    Row(
                                        modifier = Modifier.fillMaxWidth().padding(14.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.SpaceBetween,
                                    ) {
                                        Column(modifier = Modifier.weight(1f)) {
                                            Text(peer.displayName, fontWeight = FontWeight.Medium)
                                            Text(
                                                "${peer.trustLabel} · ${peer.detailLine()}",
                                                style = MaterialTheme.typography.bodySmall,
                                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                            )
                                        }
                                        TextButton(onClick = {
                                            viewModel.openDmWithPeer(peer.peerId, peer.displayName)
                                        }) {
                                            Text("发消息")
                                        }
                                    }
                                }
                            }
                        } else {
                            items(conversations, key = { it.id }) { conv ->
                                Card(
                                    modifier =
                                        Modifier
                                            .fillMaxWidth()
                                            .clickable { viewModel.selectConversation(conv.id) },
                                ) {
                                    Row(
                                        modifier = Modifier.fillMaxWidth().padding(14.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.SpaceBetween,
                                    ) {
                                        Column(modifier = Modifier.weight(1f)) {
                                            Row(
                                                verticalAlignment = Alignment.CenterVertically,
                                                horizontalArrangement = Arrangement.spacedBy(6.dp),
                                            ) {
                                                Text(
                                                    text = if (conv.isGroup) "[群] ${conv.title}" else conv.title,
                                                    fontWeight = FontWeight.SemiBold,
                                                    maxLines = 1,
                                                    overflow = TextOverflow.Ellipsis,
                                                )
                                            }
                                            Spacer(modifier = Modifier.height(2.dp))
                                            Text(
                                                text = conv.lastMessagePreview.ifBlank { "暂无消息" },
                                                style = MaterialTheme.typography.bodySmall,
                                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }
                                        if (conv.unreadCount > 0) {
                                            Badge { Text(conv.unreadCount.toString()) }
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    Box(
                        modifier = Modifier.fillMaxSize().padding(24.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            "请先在「设备」页添加并配对电脑或好友，配对后即可开始点对点对话与传文件。",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ChatDetailView(
    conversation: ConversationItem,
    messages: List<ChatMessageItem>,
    fileSharesById: Map<String, com.kaigedong.manispocket.FileShareItem>,
    statusHint: String?,
    onBack: () -> Unit,
    onSendText: (String) -> Unit,
    onSendFileUri: (Uri, Boolean, Boolean) -> Unit,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    var draft by remember(conversation.id) { mutableStateOf("") }
    var shareMode by remember { mutableStateOf(false) }
    val listState = rememberLazyListState()

    val fileCopyPicker =
        rememberLauncherForActivityResult(ActivityResultContracts.GetContent()) { uri ->
            if (uri != null) onSendFileUri(uri, false, false)
        }
    val fileSharePicker =
        rememberLauncherForActivityResult(ActivityResultContracts.GetContent()) { uri ->
            if (uri != null) onSendFileUri(uri, true, shareMode)
        }

    LaunchedEffect(messages.size) {
        if (messages.isNotEmpty()) {
            listState.scrollToItem(messages.lastIndex)
        }
    }

    Scaffold(
        modifier = modifier,
        topBar = {
            TopAppBar(
                navigationIcon = {
                    IconButton(onClick = onBack) {
                        Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "返回")
                    }
                },
                title = {
                    val headerTitle =
                        if (conversation.isGroup) {
                            "${conversation.title} (${conversation.memberPeerIds.size + 1})"
                        } else {
                            conversation.title
                        }
                    Text(
                        text = headerTitle,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                },
                actions = {
                    IconButton(onClick = { fileCopyPicker.launch("*/*") }) {
                        Icon(Icons.Filled.AttachFile, contentDescription = "发送文件副本")
                    }
                    IconButton(onClick = { fileSharePicker.launch("*/*") }) {
                        Icon(Icons.Filled.Share, contentDescription = "免下载网络共享")
                    }
                },
            )
        },
    ) { padding ->
        Column(
            modifier =
                Modifier
                    .fillMaxSize()
                    .padding(padding),
        ) {
            if (!statusHint.isNullOrBlank()) {
                Surface(
                    color = MaterialTheme.colorScheme.secondaryContainer,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Text(
                        text = statusHint,
                        style = MaterialTheme.typography.bodySmall,
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 6.dp),
                    )
                }
            }

            LazyColumn(
                state = listState,
                modifier = Modifier.weight(1f).fillMaxWidth(),
                contentPadding = PaddingValues(12.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                items(messages, key = { it.id }) { msg ->
                    val share = msg.shareId?.let { fileSharesById[it] }
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = if (msg.isOutgoing) Arrangement.End else Arrangement.Start,
                    ) {
                        Surface(
                            shape = RoundedCornerShape(12.dp),
                            color =
                                if (msg.isOutgoing) {
                                    MaterialTheme.colorScheme.primaryContainer
                                } else {
                                    MaterialTheme.colorScheme.surfaceVariant
                                },
                            modifier = Modifier.widthIn(max = 290.dp),
                        ) {
                            Column(modifier = Modifier.padding(10.dp)) {
                                if (!msg.isOutgoing) {
                                    Text(
                                        text = msg.senderName,
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.primary,
                                    )
                                }
                                when (msg.kind) {
                                    "FileShare" -> {
                                        Text(
                                            text = "网络共享 · ${msg.fileName ?: msg.body}",
                                            fontWeight = FontWeight.Medium,
                                        )
                                        val url = share?.primaryUrl
                                        if (!url.isNullOrBlank() && share.revoked.not()) {
                                            TextButton(
                                                onClick = {
                                                    try {
                                                        val intent = Intent(Intent.ACTION_VIEW, Uri.parse(url))
                                                        context.startActivity(intent)
                                                    } catch (e: Exception) {
                                                        Toast.makeText(context, "打开链接失败：${e.message}", Toast.LENGTH_SHORT).show()
                                                    }
                                                },
                                                contentPadding = PaddingValues(0.dp),
                                            ) {
                                                Text("浏览器 / 播放器直开")
                                            }
                                        } else if (share?.revoked == true) {
                                            Text(
                                                "该共享已撤销",
                                                style = MaterialTheme.typography.bodySmall,
                                                color = MaterialTheme.colorScheme.error,
                                            )
                                        }
                                    }
                                    "FileCopy", "Image" -> {
                                        Text(
                                            text = msg.fileName ?: msg.body,
                                            fontWeight = FontWeight.Medium,
                                        )
                                        val sizeStr = msg.fileSize?.let { formatByteSize(it) } ?: ""
                                        val stateStr =
                                            when (msg.transferState) {
                                                "completed" -> "已完成"
                                                "failed" -> "失败"
                                                "sending" -> "发送中 ${(msg.transferProgress * 100).toInt()}%"
                                                "receiving" -> "接收中 ${(msg.transferProgress * 100).toInt()}%"
                                                else -> ""
                                            }
                                        Text(
                                            text = listOf(sizeStr, stateStr).filter { it.isNotEmpty() }.joinToString(" · "),
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                    }
                                    else -> {
                                        Text(msg.body, style = MaterialTheme.typography.bodyMedium)
                                    }
                                }
                            }
                        }
                    }
                }
            }

            Row(
                modifier =
                    Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 12.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                OutlinedTextField(
                    value = draft,
                    onValueChange = { draft = it },
                    placeholder = { Text("输入 P2P 消息…") },
                    modifier = Modifier.weight(1f),
                    singleLine = true,
                )
                FilledIconButton(
                    onClick = {
                        if (draft.isNotBlank()) {
                            onSendText(draft)
                            draft = ""
                        }
                    },
                    enabled = draft.isNotBlank(),
                ) {
                    Icon(Icons.AutoMirrored.Filled.Send, contentDescription = "发送")
                }
            }
        }
    }
}

@Composable
private fun CreateGroupDialog(
    pairedPeers: List<PairedPeerInfo>,
    onDismiss: () -> Unit,
    onCreate: (String, List<String>) -> Unit,
) {
    var title by remember { mutableStateOf("") }
    val selected = remember { mutableStateListOf<String>() }

    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("新建多端群聊") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedTextField(
                    value = title,
                    onValueChange = { title = it },
                    label = { Text("群聊名称") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                Text("选择成员：", style = MaterialTheme.typography.labelMedium)
                pairedPeers.forEach { peer ->
                    val checked = selected.contains(peer.peerId)
                    Row(
                        modifier =
                            Modifier
                                .fillMaxWidth()
                                .clickable {
                                    if (checked) selected.remove(peer.peerId) else selected.add(peer.peerId)
                                },
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Checkbox(
                            checked = checked,
                            onCheckedChange = {
                                if (it) {
                                    if (!selected.contains(peer.peerId)) selected.add(peer.peerId)
                                } else {
                                    selected.remove(peer.peerId)
                                }
                            },
                        )
                        Text("${peer.displayName} (${peer.trustLabel})")
                    }
                }
            }
        },
        confirmButton = {
            TextButton(
                onClick = { onCreate(title, selected.toList()) },
                enabled = title.isNotBlank() && selected.isNotEmpty(),
            ) {
                Text("创建")
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text("取消") }
        },
    )
}
