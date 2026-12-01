package com.kaigedong.manispocket

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.net.Uri
import android.os.Build
import android.provider.OpenableColumns
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

class HistoryViewModel : ViewModel() {
    private var core: HistoryManager? = null
    private var syncObserver: ClipboardObserver? = null
    private var hubObserver: HubEventObserver? = null
    private var appContext: Context? = null

    private val _items = MutableStateFlow<List<ClipboardItem>>(emptyList())
    val items: StateFlow<List<ClipboardItem>> = _items

    private val _searchResults = MutableStateFlow<List<SearchResult>>(emptyList())
    val searchResults: StateFlow<List<SearchResult>> = _searchResults

    // Sync & Bluetooth-style device lifecycle state
    private val _peers = MutableStateFlow<List<DiscoveredPeer>>(emptyList())
    val peers: StateFlow<List<DiscoveredPeer>> = _peers

    private val _pairedPeers = MutableStateFlow<List<PairedPeerInfo>>(emptyList())
    val pairedPeers: StateFlow<List<PairedPeerInfo>> = _pairedPeers

    private val _pairingRequest = MutableStateFlow<PairingRequest?>(null)
    val pairingRequest: StateFlow<PairingRequest?> = _pairingRequest

    private val _syncError = MutableStateFlow<String?>(null)
    val syncError: StateFlow<String?> = _syncError

    private val _statusHint = MutableStateFlow<String?>(null)
    val statusHint: StateFlow<String?> = _statusHint

    private val _syncEnabled = MutableStateFlow(false)
    val syncEnabled: StateFlow<Boolean> = _syncEnabled

    private val _deviceName = MutableStateFlow("Android Device")
    val deviceName: StateFlow<String> = _deviceName

    // Multi-device hub: chat, groups, network shares, serverless screen sharing
    private val _conversations = MutableStateFlow<List<ConversationItem>>(emptyList())
    val conversations: StateFlow<List<ConversationItem>> = _conversations

    private val _activeConversationId = MutableStateFlow<String?>(null)
    val activeConversationId: StateFlow<String?> = _activeConversationId

    private val _chatMessages = MutableStateFlow<List<ChatMessageItem>>(emptyList())
    val chatMessages: StateFlow<List<ChatMessageItem>> = _chatMessages

    private val _fileShares = MutableStateFlow<List<FileShareItem>>(emptyList())
    val fileShares: StateFlow<List<FileShareItem>> = _fileShares

    private val _activeScreenSession = MutableStateFlow<ScreenShareSession?>(null)
    val activeScreenSession: StateFlow<ScreenShareSession?> = _activeScreenSession

    fun initialize(context: Context) {
        if (core != null) return
        appContext = context.applicationContext
        val dbPath = File(context.filesDir, "manispocket.db").absolutePath
        LogManager.i("History", "Opening database at $dbPath")
        try {
            val manager = HistoryManager(dbPath = dbPath)
            core = manager
            registerHubObserver(manager)
            LogManager.i("History", "HistoryManager created successfully")
            loadItems()
            loadPairedPeers()
            loadConversations()
            loadFileShares()
        } catch (e: Exception) {
            LogManager.e("History", "Failed to create HistoryManager", e)
        }

        // Auto-start sync if it was enabled before, so users don't have to toggle
        // the switch every time the app is reopened.
        val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val savedName = prefs.getString(KEY_DEVICE_NAME, defaultAndroidDeviceName()) ?: defaultAndroidDeviceName()
        _deviceName.value = savedName
        if (prefs.getBoolean(KEY_SYNC_ENABLED, false)) {
            LogManager.i("Sync", "Auto-starting sync (was enabled) as \"$savedName\"")
            startSync(savedName)
        }
    }

    private fun registerHubObserver(manager: HistoryManager) {
        val observer =
            object : HubEventObserver {
                override fun onHubEvent(eventJson: String) {
                    viewModelScope.launch {
                        handleHubEventJson(eventJson)
                    }
                }
            }
        hubObserver = observer
        manager.setHubEventObserver(observer)
    }

    private fun handleHubEventJson(eventJson: String) {
        try {
            val obj = JSONObject(eventJson)
            when (obj.optString("type")) {
                "message_received", "group_synced" -> {
                    val convId = obj.optString("conversation_id", "")
                    loadConversations()
                    if (convId.isNotEmpty() && _activeConversationId.value == convId) {
                        loadMessages(convId)
                    }
                }
                "delivery_updated", "transfer_updated" -> {
                    loadConversations()
                    _activeConversationId.value?.let { loadMessages(it) }
                }
                "share_updated" -> {
                    loadFileShares()
                    loadConversations()
                    _activeConversationId.value?.let { loadMessages(it) }
                }
                "screen_share_offered" -> {
                    val urlsArray = obj.optJSONArray("urls")
                    val urls = mutableListOf<String>()
                    if (urlsArray != null) {
                        for (i in 0 until urlsArray.length()) {
                            val u = urlsArray.optString(i, "").trim()
                            if (u.isNotEmpty()) urls.add(u)
                        }
                    }
                    if (urls.isNotEmpty()) {
                        val session =
                            ScreenShareSession(
                                peerId = obj.optString("peer_id", ""),
                                sessionId = obj.optString("session_id", ""),
                                hostName = obj.optString("host_name", "远程设备"),
                                urls = urls,
                                fps = obj.optInt("fps", 8).coerceIn(1, 15),
                            )
                        _activeScreenSession.value = session
                        _statusHint.value = "已建立与「${session.hostName}」的 P2P 屏幕直连（无中转服务器）"
                    }
                }
                "screen_share_stopped" -> {
                    val sid = obj.optString("session_id", "")
                    if (_activeScreenSession.value?.sessionId == sid || sid.isEmpty()) {
                        _activeScreenSession.value = null
                        _statusHint.value = "远程屏幕共享已断开"
                    }
                }
            }
        } catch (e: Exception) {
            LogManager.e("Hub", "Failed to parse hub event: $eventJson", e)
        }
    }

    // ── Sync & Bluetooth-style Device Lifecycle ──────────────────

    fun startSync(
        deviceName: String,
        deviceId: String? = null,
    ) {
        val core = this.core ?: return
        val cleanName = deviceName.trim().ifEmpty { defaultAndroidDeviceName() }
        _deviceName.value = cleanName
        val id = deviceId ?: getOrCreateDeviceId(appContext!!)
        loadPairedPeers()
        syncObserver =
            ManisPocketClipboardObserver(
                onItemReceivedCb = { item ->
                    LogManager.i("Sync", "Received item: ${item.title.take(80)}")
                    viewModelScope.launch {
                        var applied = false
                        try {
                            if (core.syncShouldApplyCurrentClipboard(item.id)) {
                                val context = appContext ?: error("App context unavailable")
                                val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                val text =
                                    item.contents
                                        .firstOrNull { content ->
                                            content.contentType == "text/plain;charset=utf-8" ||
                                                content.contentType == "text/plain"
                                        }?.value
                                        ?.toString(Charsets.UTF_8)
                                if (text == null) {
                                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                                        clipboard.clearPrimaryClip()
                                    } else {
                                        clipboard.setPrimaryClip(ClipData.newPlainText("Manis Pocket", ""))
                                    }
                                    applied = true
                                } else {
                                    clipboard.setPrimaryClip(ClipData.newPlainText("Manis Pocket", text))
                                    applied = clipboard.primaryClip
                                        ?.getItemAt(0)
                                        ?.text
                                        ?.toString() == text
                                    if (applied) {
                                        core.add(item, maxSize = 500, isUnlimited = false)
                                        loadItems()
                                    }
                                }
                            }
                        } catch (e: Exception) {
                            LogManager.e("Sync", "Failed to apply synced clipboard", e)
                        }
                        core.syncConfirmCurrentClipboard(item.id, applied)
                    }
                },
                onItemDeletedCb = { itemId ->
                    LogManager.d("Sync", "Remote delete: $itemId")
                    viewModelScope.launch {
                        try {
                            core.delete(itemId)
                            loadItems()
                        } catch (e: Exception) {
                            LogManager.e("Sync", "Failed to delete synced item", e)
                        }
                    }
                },
                onItemUpdatedCb = { item ->
                    LogManager.d("Sync", "Remote update: ${item.title.take(80)}")
                    viewModelScope.launch {
                        try {
                            core.add(item, maxSize = 500, isUnlimited = false)
                            loadItems()
                        } catch (e: Exception) {
                            LogManager.e("Sync", "Failed to update synced item", e)
                        }
                    }
                },
                onPeerDiscoveredCb = { peerId, displayName, addresses, isConnected ->
                    LogManager.i("Sync", "Peer: $displayName (connected=$isConnected, addrs=${addresses.size})")
                    val list = _peers.value.toMutableList()
                    list.removeAll { it.peerId == peerId }
                    list.add(DiscoveredPeer(peerId, displayName, addresses, isConnected, false))
                    _peers.value = list
                    loadPairedPeers()
                },
                onPeerLostCb = { peerId ->
                    _peers.value = _peers.value.filter { it.peerId != peerId }
                    loadPairedPeers()
                },
                onPairingRequestCb = { peerId, displayName, pin ->
                    LogManager.i("Sync", "Pairing request from $displayName (pin=$pin)")
                    _pairingRequest.value = PairingRequest(peerId, displayName, pin)
                },
                onPairingCompleteCb = { peerId, success ->
                    LogManager.i("Sync", "Pairing complete: peer=$peerId success=$success")
                    if (success) {
                        val name = _peers.value.find { it.peerId == peerId }?.displayName ?: peerId
                        core.savePairedPeer(peerId, name, false)
                    } else {
                        core.removePairedPeer(peerId)
                    }
                    loadPairedPeers()
                    _pairingRequest.value = null
                },
                onListeningCb = { address ->
                    LogManager.i("Sync", "Listening on $address")
                },
                onErrorCb = { code, message ->
                    LogManager.e("Sync", "Error $code: $message")
                    _syncError.value = "Sync error: $message"
                },
                onFileChunkCb = { requestId, fileName, fileSize, chunkIndex, totalChunks, data ->
                    LogManager.d("FileTransfer", "Chunk $chunkIndex/$totalChunks of $fileName")
                    FileDownloadManager.receiveChunk(requestId, fileName, fileSize, chunkIndex, totalChunks, data)
                },
                onFileDownloadCompleteCb = { requestId, filePath, success ->
                    LogManager.i("FileTransfer", "Download complete: $filePath success=$success")
                    FileDownloadManager.complete(requestId, filePath, success)
                },
            )

        try {
            core.startSync(cleanName, id, syncObserver!!)
            val clipboard = appContext?.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
            val initialText =
                try {
                    clipboard
                        ?.primaryClip
                        ?.getItemAt(0)
                        ?.text
                        ?.toString()
                } catch (e: Exception) {
                    LogManager.e("Sync", "Cannot read initial clipboard", e)
                    null
                }
            if (initialText != null && initialText.isNotEmpty()) {
                core.syncObserveLocalClipboard(textContent(initialText))
            }
            _syncEnabled.value = true
            appContext
                ?.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                ?.edit()
                ?.putBoolean(KEY_SYNC_ENABLED, true)
                ?.putString(KEY_DEVICE_NAME, cleanName)
                ?.apply()
            acquireMulticastLock()
            LogManager.i("Sync", "Sync started (via HistoryManager)")
        } catch (e: Exception) {
            LogManager.e("Sync", "Failed to start sync", e)
        }
    }

    fun stopSync() {
        try {
            core?.stopSync()
            _syncEnabled.value = false
            appContext
                ?.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                ?.edit()
                ?.putBoolean(KEY_SYNC_ENABLED, false)
                ?.apply()
            releaseMulticastLock()
            LogManager.i("Sync", "Sync stopped")
        } catch (e: Exception) {
            LogManager.e("Sync", "Failed to stop sync", e)
        }
        syncObserver = null
    }

    // ── Multicast lock (required for mDNS on Android) ────────────

    private var multicastLock: android.net.wifi.WifiManager.MulticastLock? = null

    private fun acquireMulticastLock() {
        val ctx = appContext ?: return
        val wifi = ctx.getSystemService(Context.WIFI_SERVICE) as? android.net.wifi.WifiManager
        multicastLock =
            wifi?.createMulticastLock("manispocket-mdns")?.apply {
                setReferenceCounted(false)
                try {
                    acquire()
                    LogManager.i("Sync", "MulticastLock acquired")
                } catch (e: Exception) {
                    LogManager.e("Sync", "Failed to acquire MulticastLock", e)
                }
            }
    }

    private fun releaseMulticastLock() {
        multicastLock?.let { lock ->
            try {
                if (lock.isHeld) lock.release()
                LogManager.i("Sync", "MulticastLock released")
            } catch (e: Exception) {
                LogManager.e("Sync", "Failed to release MulticastLock", e)
            }
        }
        multicastLock = null
    }

    fun refreshDiscovery() {
        core?.syncRefreshDiscovery()
        LogManager.d("Sync", "Discovery refreshed")
    }

    fun loadPairedPeers() {
        val jsonList = core?.getPairedPeers() ?: emptyList()
        _pairedPeers.value =
            jsonList.mapNotNull { json ->
                try {
                    val obj = JSONObject(json)
                    val peerId = obj.getString("peerId")
                    val name = obj.optString("displayName", peerId).ifBlank { peerId }
                    val isAdmin = obj.optBoolean("isAdmin", false)
                    val isOnline = obj.optBoolean("isOnline", false)
                    val trustTier = obj.optString("trustTier", "self_device")
                    val autoConnect = obj.optBoolean("autoConnect", true)
                    val lastGoodAddr =
                        if (obj.isNull("lastGoodAddr")) null else obj.optString("lastGoodAddr", "").ifBlank { null }
                    val addresses = mutableListOf<String>()
                    val addrArr = obj.optJSONArray("addresses")
                    if (addrArr != null) {
                        for (i in 0 until addrArr.length()) {
                            val a = addrArr.optString(i, "").trim()
                            if (a.isNotEmpty()) addresses.add(a)
                        }
                    }
                    PairedPeerInfo(
                        peerId = peerId,
                        displayName = name,
                        isOnline = isOnline,
                        isAdmin = isAdmin,
                        trustTier = trustTier,
                        addresses = addresses,
                        lastGoodAddr = lastGoodAddr,
                        autoConnect = autoConnect,
                    )
                } catch (_: Exception) {
                    null
                }
            }
    }

    fun connectPeer(peerId: String) {
        viewModelScope.launch {
            try {
                core?.syncConnectPeer(peerId)
                _statusHint.value = "正在按多网卡路由表依次尝试连接（LAN / ZeroTier）…"
                loadPairedPeers()
            } catch (e: Exception) {
                LogManager.e("Sync", "Failed to connect peer $peerId", e)
                _statusHint.value = "连接失败：${e.message}"
            }
        }
    }

    fun disconnectPeer(peerId: String) {
        viewModelScope.launch {
            try {
                core?.syncDisconnectPeer(peerId)
                _statusHint.value = "已手动断开连接（点击「连接」可重新接入）"
                loadPairedPeers()
            } catch (e: Exception) {
                LogManager.e("Sync", "Failed to disconnect peer $peerId", e)
                _statusHint.value = "断开失败：${e.message}"
            }
        }
    }

    fun togglePeerAutoConnect(
        peerId: String,
        currentEnabled: Boolean,
    ) {
        val next = !currentEnabled
        viewModelScope.launch {
            try {
                core?.syncSetPeerAutoConnect(peerId, next)
                _statusHint.value = if (next) "已开启该设备的自动连接" else "已关闭自动连接（后续仅手动点击时接入）"
                loadPairedPeers()
            } catch (e: Exception) {
                LogManager.e("Sync", "Failed to update auto-connect for $peerId", e)
                _statusHint.value = "更新自动连接失败：${e.message}"
            }
        }
    }

    fun togglePeerTrustTier(
        peerId: String,
        currentTier: String,
    ) {
        val nextTier = if (currentTier == "friend") "self_device" else "friend"
        viewModelScope.launch {
            try {
                core?.syncSetPeerTrustTier(peerId, nextTier)
                _statusHint.value =
                    if (nextTier == "friend") {
                        "已切换为「好友」：仅对话与文件，剪贴板与屏幕已隔离"
                    } else {
                        "已切换为「自用设备」：允许剪贴板同步与 P2P 屏幕直连"
                    }
                loadPairedPeers()
            } catch (e: Exception) {
                LogManager.e("Sync", "Failed to update trust tier for $peerId", e)
                _statusHint.value = "更新设备角色失败：${e.message}"
            }
        }
    }

    fun requestPairing(peerId: String) {
        core?.syncRequestPairing(peerId)
        _statusHint.value = "已发送配对请求，请在两台设备上核对验证码"
        LogManager.i("Sync", "Pairing requested with $peerId")
    }

    fun acceptPairing(
        peerId: String,
        pin: String,
    ) {
        core?.syncAcceptPairing(peerId, pin)
        LogManager.i("Sync", "Pairing accepted: $peerId")
    }

    fun rejectPairing(peerId: String) {
        core?.syncRejectPairing(peerId)
        _pairingRequest.value = null
    }

    fun unpair(peerId: String) {
        core?.unpair(peerId)
        loadPairedPeers()
        LogManager.i("Sync", "Unpaired: $peerId")
        _peers.value = _peers.value.filter { it.peerId != peerId }
        _statusHint.value = "已删除该设备 / 好友并断开连接"
    }

    fun requestFile(
        peerId: String,
        filePath: String,
    ) {
        core?.requestFile(peerId, filePath)
        LogManager.i("FileTransfer", "Requesting file: $filePath from $peerId")
    }

    fun addPeerAddress(address: String) {
        val clean = address.trim()
        if (clean.isEmpty()) return
        core?.syncAddPeerAddress(clean)
        _statusHint.value = "正在直连 $clean… 对端响应后将出现在「附近发现」中可点击配对"
        LogManager.i("Sync", "Dialing: $clean")
    }

    // ── Multi-device Chat, Groups & File Shares ──────────────────

    fun loadConversations() {
        viewModelScope.launch {
            val manager = core ?: return@launch
            try {
                val json = withContext(Dispatchers.IO) { manager.hubListConversationsJson() }
                val arr = JSONArray(json)
                val list = mutableListOf<ConversationItem>()
                for (i in 0 until arr.length()) {
                    val obj = arr.getJSONObject(i)
                    val members = mutableListOf<String>()
                    val mArr = obj.optJSONArray("member_peer_ids")
                    if (mArr != null) {
                        for (j in 0 until mArr.length()) {
                            members.add(mArr.optString(j, ""))
                        }
                    }
                    list.add(
                        ConversationItem(
                            id = obj.getString("id"),
                            isGroup = obj.optString("kind", "Direct") == "Group",
                            title = obj.optString("title", "对话"),
                            memberPeerIds = members,
                            updatedAt = obj.optLong("updated_at", 0L),
                            unreadCount = obj.optLong("unread_count", 0L),
                            lastMessagePreview = obj.optString("last_message_preview", ""),
                        ),
                    )
                }
                _conversations.value = list
            } catch (e: Exception) {
                LogManager.e("Hub", "Failed to load conversations", e)
            }
        }
    }

    fun openDmWithPeer(
        peerId: String,
        displayName: String,
        onOpened: (() -> Unit)? = null,
    ) {
        viewModelScope.launch {
            val manager = core ?: return@launch
            try {
                val json =
                    withContext(Dispatchers.IO) {
                        manager.hubEnsureDmConversationJson(peerId, displayName)
                    }
                val convId = JSONObject(json).getString("id")
                loadConversations()
                selectConversation(convId)
                onOpened?.invoke()
            } catch (e: Exception) {
                LogManager.e("Hub", "Failed to open DM with $peerId", e)
                _statusHint.value = "无法打开对话：${e.message}"
            }
        }
    }

    fun selectConversation(conversationId: String?) {
        _activeConversationId.value = conversationId
        if (conversationId == null) {
            _chatMessages.value = emptyList()
            return
        }
        viewModelScope.launch {
            try {
                withContext(Dispatchers.IO) {
                    core?.hubMarkConversationRead(conversationId)
                }
                loadConversations()
                loadMessages(conversationId)
            } catch (e: Exception) {
                LogManager.e("Hub", "Failed to select conversation $conversationId", e)
            }
        }
    }

    fun loadMessages(conversationId: String) {
        viewModelScope.launch {
            val manager = core ?: return@launch
            try {
                val json = withContext(Dispatchers.IO) { manager.hubListMessagesJson(conversationId, 200u) }
                val arr = JSONArray(json)
                val list = mutableListOf<ChatMessageItem>()
                for (i in 0 until arr.length()) {
                    val obj = arr.getJSONObject(i)
                    list.add(
                        ChatMessageItem(
                            id = obj.getString("id"),
                            conversationId = obj.getString("conversation_id"),
                            senderName = obj.optString("sender_name", ""),
                            isOutgoing = obj.optBoolean("is_outgoing", false),
                            kind = obj.optString("kind", "Text"),
                            body = obj.optString("body", ""),
                            fileName = if (obj.isNull("file_name")) null else obj.optString("file_name"),
                            fileSize = if (obj.isNull("file_size")) null else obj.optLong("file_size"),
                            localPath = if (obj.isNull("local_path")) null else obj.optString("local_path"),
                            transferState = if (obj.isNull("transfer_state")) null else obj.optString("transfer_state"),
                            transferProgress = obj.optDouble("transfer_progress", 0.0),
                            shareId = if (obj.isNull("share_id")) null else obj.optString("share_id"),
                            createdAt = obj.optLong("created_at", 0L),
                            deliveryState = obj.optString("delivery_state", "sent"),
                        ),
                    )
                }
                _chatMessages.value = list
            } catch (e: Exception) {
                LogManager.e("Hub", "Failed to load messages for $conversationId", e)
            }
        }
    }

    fun createGroup(
        title: String,
        memberPeerIds: List<String>,
    ) {
        val cleanTitle = title.trim()
        if (cleanTitle.isEmpty() || memberPeerIds.isEmpty()) return
        viewModelScope.launch {
            val manager = core ?: return@launch
            try {
                val json =
                    withContext(Dispatchers.IO) {
                        manager.hubCreateGroupConversationJson(cleanTitle, memberPeerIds)
                    }
                val convId = JSONObject(json).getString("id")
                loadConversations()
                selectConversation(convId)
            } catch (e: Exception) {
                LogManager.e("Hub", "Failed to create group", e)
                _statusHint.value = "建群失败：${e.message}"
            }
        }
    }

    fun sendChatText(
        conversationId: String,
        body: String,
    ) {
        val clean = body.trim()
        if (clean.isEmpty()) return
        viewModelScope.launch {
            val manager = core ?: return@launch
            try {
                withContext(Dispatchers.IO) {
                    manager.hubSendChatTextJson(conversationId, _deviceName.value, clean)
                }
                loadMessages(conversationId)
                loadConversations()
            } catch (e: Exception) {
                LogManager.e("Hub", "Failed to send chat text", e)
                _statusHint.value = "发送失败：${e.message}"
            }
        }
    }

    fun sendChatFileUri(
        conversationId: String,
        uri: Uri,
        asNetworkShare: Boolean,
        readWrite: Boolean = false,
    ) {
        val ctx = appContext ?: return
        val manager = core ?: return
        viewModelScope.launch {
            try {
                val localFile = withContext(Dispatchers.IO) { copyUriToSharedCache(ctx, uri) }
                withContext(Dispatchers.IO) {
                    if (asNetworkShare) {
                        manager.hubSharePathJson(conversationId, _deviceName.value, localFile.absolutePath, readWrite)
                    } else {
                        manager.hubSendChatFileJson(conversationId, _deviceName.value, localFile.absolutePath)
                    }
                }
                loadMessages(conversationId)
                loadConversations()
                loadFileShares()
                _statusHint.value = if (asNetworkShare) "已发布免下载网络共享链接" else "正在 P2P 分片发送文件…"
            } catch (e: Exception) {
                LogManager.e("Hub", "Failed to send/share URI", e)
                _statusHint.value = "文件发送失败：${e.message}"
            }
        }
    }

    private fun copyUriToSharedCache(
        context: Context,
        uri: Uri,
    ): File {
        var displayName = "shared-${System.currentTimeMillis()}"
        context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
            if (cursor.moveToFirst()) {
                val idx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                if (idx >= 0) {
                    val name = cursor.getString(idx)
                    if (!name.isNullOrBlank()) displayName = name
                }
            }
        }
        val safeName = displayName.replace(Regex("[^a-zA-Z0-9._\\-\\u4e00-\\u9fa5]"), "_")
        val dir = File(context.cacheDir, "hub_outbound").apply { mkdirs() }
        val out = File(dir, safeName)
        context.contentResolver.openInputStream(uri)?.use { input ->
            out.outputStream().use { output -> input.copyTo(output) }
        } ?: error("无法读取所选文件")
        return out
    }

    fun loadFileShares() {
        viewModelScope.launch {
            val manager = core ?: return@launch
            try {
                val json = withContext(Dispatchers.IO) { manager.hubListFileSharesJson() }
                val arr = JSONArray(json)
                val list = mutableListOf<FileShareItem>()
                for (i in 0 until arr.length()) {
                    val obj = arr.getJSONObject(i)
                    val urls = mutableListOf<String>()
                    val uArr = obj.optJSONArray("urls")
                    if (uArr != null) {
                        for (j in 0 until uArr.length()) {
                            val u = uArr.optString(j, "").trim()
                            if (u.isNotEmpty()) urls.add(u)
                        }
                    }
                    list.add(
                        FileShareItem(
                            id = obj.getString("id"),
                            ownerName = obj.optString("owner_name", ""),
                            isLocal = obj.optBoolean("is_local", false),
                            displayName = obj.optString("display_name", "未命名"),
                            isDir = obj.optBoolean("is_dir", false),
                            sizeBytes = obj.optLong("size_bytes", 0L),
                            isReadWrite = obj.optString("access_mode", "ReadOnly") == "ReadWrite",
                            urls = urls,
                            revoked = obj.optBoolean("revoked", false),
                        ),
                    )
                }
                _fileShares.value = list
            } catch (e: Exception) {
                LogManager.e("Hub", "Failed to load file shares", e)
            }
        }
    }

    fun toggleShareAccessMode(
        shareId: String,
        currentReadWrite: Boolean,
    ) {
        viewModelScope.launch {
            try {
                withContext(Dispatchers.IO) {
                    core?.hubSetShareAccessMode(shareId, !currentReadWrite)
                }
                loadFileShares()
                _statusHint.value = if (!currentReadWrite) "已切换为可读写" else "已切换为只读"
            } catch (e: Exception) {
                LogManager.e("Hub", "Failed to toggle share access mode", e)
                _statusHint.value = "切换权限失败：${e.message}"
            }
        }
    }

    fun revokeShare(shareId: String) {
        viewModelScope.launch {
            try {
                withContext(Dispatchers.IO) {
                    core?.hubRevokeFileShare(shareId)
                }
                loadFileShares()
                _statusHint.value = "已立即撤销网络共享（410 Gone）"
            } catch (e: Exception) {
                LogManager.e("Hub", "Failed to revoke share", e)
                _statusHint.value = "撤销失败：${e.message}"
            }
        }
    }

    // ── Serverless Direct P2P Screen Sharing ─────────────────────

    fun requestScreenShare(peer: PairedPeerInfo) {
        if (!peer.isSelfDevice) {
            _statusHint.value = "出于安全隔离，仅支持直连「自用设备」的屏幕"
            return
        }
        if (!peer.isOnline) {
            _statusHint.value = "设备当前未连接，请先在「设备」页点击「连接」后再直连屏幕"
            return
        }
        viewModelScope.launch {
            val manager = core ?: return@launch
            try {
                withContext(Dispatchers.IO) {
                    manager.hubRequestScreenShare(peer.peerId, _deviceName.value)
                }
                _statusHint.value = "已通过 P2P 直连向「${peer.displayName}」请求屏幕画面（无中转服务器）…"
            } catch (e: Exception) {
                LogManager.e("Screen", "Failed to request screen share", e)
                _statusHint.value = "发起 P2P 屏幕共享失败：${e.message}"
            }
        }
    }

    fun stopScreenShare() {
        val current = _activeScreenSession.value ?: return
        _activeScreenSession.value = null
        viewModelScope.launch {
            withContext(Dispatchers.IO) {
                core?.hubStopScreenShare(current.sessionId, current.peerId)
            }
            _statusHint.value = "已断开与「${current.hostName}」的屏幕直连"
        }
    }

    // ── History ──────────────────────────────────────────────────

    fun loadItems() {
        viewModelScope.launch {
            core?.let { manager ->
                try {
                    _items.value = manager.load()
                } catch (e: Exception) {
                    LogManager.e("History", "Failed to load items", e)
                    _items.value = emptyList()
                }
            }
        }
    }

    fun addItem(item: ClipboardItem) {
        viewModelScope.launch {
            core?.let { manager ->
                try {
                    val result = manager.add(item, maxSize = 500, isUnlimited = false)
                    manager.syncBroadcastItem(item)
                    LogManager.i("Sync", "Observed clipboard id=${result.id.take(8)} title=${item.title.take(40)}")
                } catch (e: Exception) {
                    LogManager.e("History", "Failed to add item", e)
                }
                loadItems()
            }
        }
    }

    fun observeCurrentClipboard(text: String?) {
        if (text == null || text.isEmpty()) return
        core?.syncObserveLocalClipboard(textContent(text))
    }

    private fun textContent(text: String): ClipboardContent =
        ClipboardContent(
            contentType = "public.utf8-plain-text",
            value = text.toByteArray(Charsets.UTF_8),
        )

    fun deleteItem(id: String) {
        viewModelScope.launch {
            core?.let { manager ->
                try {
                    manager.delete(id)
                    manager.syncBroadcastDeletion(id)
                } catch (e: Exception) {
                    LogManager.e("History", "Failed to delete item", e)
                }
                loadItems()
            }
        }
    }

    fun togglePin(id: String) {
        viewModelScope.launch {
            core?.let { manager ->
                try {
                    manager.togglePin(id, listOf("b", "c", "d", "e", "f", "g", "h", "i", "j", "k"))
                } catch (e: Exception) {
                    LogManager.e("History", "Failed to toggle pin", e)
                }
                loadItems()
            }
        }
    }

    fun search(
        query: String,
        mode: SearchMode = SearchMode.MIXED,
    ) {
        viewModelScope.launch {
            core?.let { manager ->
                try {
                    _searchResults.value = manager.search(query, _items.value, mode)
                } catch (e: Exception) {
                    LogManager.e("History", "Search failed", e)
                }
            }
        }
    }

    fun clearError() {
        _syncError.value = null
    }

    fun clearStatusHint() {
        _statusHint.value = null
    }

    fun dismissPairingRequest() {
        _pairingRequest.value = null
    }

    override fun onCleared() {
        super.onCleared()
        stopSync()
        LogManager.i("History", "ViewModel cleared")
        core = null
    }

    companion object {
        private const val PREFS_NAME = "manis_pocket_sync"
        private const val KEY_DEVICE_ID = "device_id"
        private const val KEY_SYNC_ENABLED = "sync_enabled"
        private const val KEY_DEVICE_NAME = "device_name"

        private fun defaultAndroidDeviceName(): String {
            val model = Build.MODEL?.trim().orEmpty()
            return if (model.isNotEmpty()) model else "Android Device"
        }

        fun getOrCreateDeviceId(context: Context): String {
            val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            var id = prefs.getString(KEY_DEVICE_ID, null)
            if (id == null) {
                id =
                    java.util.UUID
                        .randomUUID()
                        .toString()
                prefs.edit().putString(KEY_DEVICE_ID, id).apply()
                LogManager.i("Sync", "Created persistent device ID: $id")
            }
            return id
        }
    }
}

// ── Hub & Sync UI Data Classes ──────────────────────────────────

data class DiscoveredPeer(
    val peerId: String,
    val displayName: String,
    val addresses: List<String>,
    val isConnected: Boolean,
    val isAdmin: Boolean = false,
)

data class PairedPeerInfo(
    val peerId: String,
    val displayName: String,
    val isOnline: Boolean,
    val isAdmin: Boolean = false,
    val trustTier: String = "self_device",
    val addresses: List<String> = emptyList(),
    val lastGoodAddr: String? = null,
    val autoConnect: Boolean = true,
) {
    val isSelfDevice: Boolean get() = trustTier != "friend"
    val trustLabel: String get() = if (isSelfDevice) "自用设备" else "好友"

    fun preferredHost(): String? {
        extractMultiaddrHost(lastGoodAddr)?.let { return it }
        for (addr in addresses) {
            extractMultiaddrHost(addr)?.let { return it }
        }
        return null
    }

    fun knownHosts(): List<String> {
        val out = linkedSetOf<String>()
        extractMultiaddrHost(lastGoodAddr)?.let { out.add(it) }
        for (addr in addresses) {
            extractMultiaddrHost(addr)?.let { out.add(it) }
        }
        return out.toList()
    }

    fun detailLine(): String {
        val state = if (isOnline) "已连接" else "未连接"
        val hosts = knownHosts()
        return when {
            hosts.isEmpty() -> "$state · ${shortPeerId(peerId)}"
            hosts.size == 1 -> "$state · ${hosts.first()}"
            else -> "$state · ${hosts.first()} (+${hosts.size - 1} 网卡)"
        }
    }
}

data class PairingRequest(
    val peerId: String,
    val displayName: String,
    val pin: String,
)

data class ConversationItem(
    val id: String,
    val isGroup: Boolean,
    val title: String,
    val memberPeerIds: List<String>,
    val updatedAt: Long,
    val unreadCount: Long,
    val lastMessagePreview: String,
)

data class ChatMessageItem(
    val id: String,
    val conversationId: String,
    val senderName: String,
    val isOutgoing: Boolean,
    val kind: String,
    val body: String,
    val fileName: String?,
    val fileSize: Long?,
    val localPath: String?,
    val transferState: String?,
    val transferProgress: Double,
    val shareId: String?,
    val createdAt: Long,
    val deliveryState: String,
)

data class FileShareItem(
    val id: String,
    val ownerName: String,
    val isLocal: Boolean,
    val displayName: String,
    val isDir: Boolean,
    val sizeBytes: Long,
    val isReadWrite: Boolean,
    val urls: List<String>,
    val revoked: Boolean,
) {
    val primaryUrl: String? get() = urls.firstOrNull()
}

data class ScreenShareSession(
    val peerId: String,
    val sessionId: String,
    val hostName: String,
    val urls: List<String>,
    val fps: Int,
)

fun extractMultiaddrHost(multiaddr: String?): String? {
    val raw = multiaddr?.trim().orEmpty()
    if (raw.isEmpty()) return null
    val parts = raw.split('/').filter { it.isNotEmpty() }
    var i = 0
    while (i + 1 < parts.size) {
        if (parts[i] == "ip4" || parts[i] == "ip6") {
            val host = parts[i + 1]
            if (host != "127.0.0.1" && host != "::1" && host != "0.0.0.0") {
                return host
            }
        }
        i += 2
    }
    return null
}

fun shortPeerId(peerId: String): String = if (peerId.length <= 12) peerId else "${peerId.take(6)}…${peerId.takeLast(4)}"

fun formatByteSize(bytes: Long): String {
    if (bytes <= 0L) return "0 B"
    val units = arrayOf("B", "KB", "MB", "GB", "TB")
    var value = bytes.toDouble()
    var idx = 0
    while (value >= 1024.0 && idx < units.lastIndex) {
        value /= 1024.0
        idx++
    }
    return if (idx == 0) "$bytes B" else String.format("%.1f %s", value, units[idx])
}

// ── ClipboardObserver UniFFI implementation ──────────────────────

class ManisPocketClipboardObserver(
    private val onItemReceivedCb: (ClipboardItem) -> Unit,
    private val onItemDeletedCb: (String) -> Unit,
    private val onItemUpdatedCb: (ClipboardItem) -> Unit,
    private val onPeerDiscoveredCb: (peerId: String, displayName: String, addresses: List<String>, isConnected: Boolean) -> Unit,
    private val onPeerLostCb: (String) -> Unit,
    private val onPairingRequestCb: (peerId: String, displayName: String, pin: String) -> Unit,
    private val onPairingCompleteCb: (peerId: String, success: Boolean) -> Unit,
    private val onListeningCb: (String) -> Unit,
    private val onErrorCb: (code: Int, message: String) -> Unit,
    private val onFileChunkCb: (
        requestId: String,
        fileName: String,
        fileSize: Long,
        chunkIndex: Int,
        totalChunks: Int,
        data: ByteArray,
    ) -> Unit,
    private val onFileDownloadCompleteCb: (requestId: String, filePath: String, success: Boolean) -> Unit,
) : ClipboardObserver {
    override fun onItemReceived(item: ClipboardItem) = onItemReceivedCb(item)

    override fun onItemDeleted(itemId: String) = onItemDeletedCb(itemId)

    override fun onItemUpdated(item: ClipboardItem) = onItemUpdatedCb(item)

    override fun onPeerDiscovered(
        peerId: String,
        displayName: String,
        addresses: List<String>,
        isConnected: Boolean,
    ) = onPeerDiscoveredCb(peerId, displayName, addresses, isConnected)

    override fun onPeerLost(peerId: String) = onPeerLostCb(peerId)

    override fun onPairingRequest(
        peerId: String,
        displayName: String,
        pin: String,
    ) = onPairingRequestCb(peerId, displayName, pin)

    override fun onPairingComplete(
        peerId: String,
        success: Boolean,
    ) = onPairingCompleteCb(peerId, success)

    override fun onListening(address: String) = onListeningCb(address)

    override fun onError(
        code: Int,
        message: String,
    ) = onErrorCb(code, message)

    override fun onFileChunk(
        requestId: String,
        fileName: String,
        fileSize: Long,
        chunkIndex: Int,
        totalChunks: Int,
        data: ByteArray,
    ) = onFileChunkCb(requestId, fileName, fileSize, chunkIndex, totalChunks, data)

    override fun onFileDownloadComplete(
        requestId: String,
        filePath: String,
        success: Boolean,
    ) = onFileDownloadCompleteCb(requestId, filePath, success)
}
