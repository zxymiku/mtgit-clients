package com.mtgit.client

import android.Manifest
import android.annotation.SuppressLint
import android.app.AlertDialog
import android.app.DownloadManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.provider.Settings
import android.webkit.CookieManager
import android.webkit.URLUtil
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.Toast
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import java.util.concurrent.atomic.AtomicBoolean

private const val MTGIT_ORIGIN = "https://mtgit.zxymiku.top"

internal fun isMtgitOrigin(uri: Uri): Boolean = uri.scheme == "https" &&
    uri.host.equals("mtgit.zxymiku.top", ignoreCase = true) && uri.userInfo == null &&
    (uri.port == -1 || uri.port == 443)

internal fun isMtgitPushUrl(url: String): Boolean {
    val uri = Uri.parse(url)
    return isMtgitOrigin(uri) && uri.encodedPath?.matches(Regex("/ntfy/[A-Za-z0-9_-]+/json")) == true &&
        uri.encodedQuery == null && uri.encodedFragment == null
}

class MainActivity : AppCompatActivity() {

    private lateinit var webView: WebView
    private var filePathCallback: ValueCallback<Array<Uri>>? = null
    private val updateBusy = AtomicBoolean(false)

    private val fileChooserLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { result ->
        val callback = filePathCallback ?: return@registerForActivityResult
        filePathCallback = null
        val data = result.data
        val uris: Array<Uri>? = when {
            result.resultCode != RESULT_OK || data == null -> null
            data.clipData != null -> {
                val count = data.clipData!!.itemCount
                Array(count) { i -> data.clipData!!.getItemAt(i).uri }
            }
            data.data != null -> arrayOf(data.data!!)
            else -> null
        }
        callback.onReceiveValue(uris)
    }

    private val notifPermissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { granted ->
        if (!granted) {
            Toast.makeText(
                this,
                "未开启通知权限，将无法在通知栏及时收到组长催促，可在系统设置中随时开启。",
                Toast.LENGTH_LONG
            ).show()
        }
    }

    @SuppressLint("SetJavaScriptEnabled")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        webView = WebView(this)
        setContentView(webView)

        val settings = webView.settings
        settings.javaScriptEnabled = true
        settings.domStorageEnabled = true
        settings.allowFileAccess = false
        settings.mediaPlaybackRequiresUserGesture = false
        settings.mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
        settings.cacheMode = WebSettings.LOAD_DEFAULT
        settings.useWideViewPort = true
        settings.loadWithOverviewMode = true

        CookieManager.getInstance().setAcceptCookie(true)
        CookieManager.getInstance().setAcceptThirdPartyCookies(webView, false)

        if (WebViewFeature.isFeatureSupported(WebViewFeature.WEB_MESSAGE_LISTENER)) {
            WebViewCompat.addWebMessageListener(webView, "MtGitNative", setOf(MTGIT_ORIGIN)) { _, message, origin, mainFrame, _ ->
                if (mainFrame && isMtgitOrigin(origin) && webView.url?.let { isMtgitOrigin(Uri.parse(it)) } == true) {
                    val payload = message.data.orEmpty()
                    if (payload.length <= 4096) runCatching { handleWebMessage(JSONObject(payload)) }
                }
            }
        }

        webView.webViewClient = object : WebViewClient() {
            override fun shouldOverrideUrlLoading(view: WebView?, request: WebResourceRequest?): Boolean {
                val uri = request?.url ?: return true
                if (isMtgitOrigin(uri)) return false
                if (request.isForMainFrame && uri.scheme in setOf("https", "http")) {
                    runCatching { startActivity(Intent(Intent.ACTION_VIEW, uri)) }
                }
                return true
            }
        }

        webView.webChromeClient = object : WebChromeClient() {
            override fun onShowFileChooser(
                webView: WebView?,
                callback: ValueCallback<Array<Uri>>?,
                fileChooserParams: FileChooserParams?
            ): Boolean {
                filePathCallback?.onReceiveValue(null)
                filePathCallback = callback
                val intent = fileChooserParams?.createIntent() ?: Intent(Intent.ACTION_GET_CONTENT).apply {
                    addCategory(Intent.CATEGORY_OPENABLE)
                    type = "*/*"
                    putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                }
                try {
                    fileChooserLauncher.launch(intent)
                } catch (_: Exception) {
                    filePathCallback = null
                    callback?.onReceiveValue(null)
                }
                return true
            }
        }

        webView.setDownloadListener { url, userAgent, contentDisposition, mimetype, _ ->
            val uri = Uri.parse(url)
            if (!isMtgitOrigin(uri)) return@setDownloadListener
            val req = DownloadManager.Request(uri)
            req.setMimeType(mimetype)
            req.addRequestHeader("User-Agent", userAgent)
            val cookies = CookieManager.getInstance().getCookie(url)
            if (!cookies.isNullOrEmpty()) req.addRequestHeader("Cookie", cookies)
            val fileName = URLUtil.guessFileName(url, contentDisposition, mimetype)
            req.setTitle(fileName)
            req.setDescription("正在下载项目图纸或压缩包...")
            req.setNotificationVisibility(DownloadManager.Request.VISIBILITY_VISIBLE_NOTIFY_COMPLETED)
            req.setDestinationInExternalPublicDir(Environment.DIRECTORY_DOWNLOADS, fileName)
            val dm = getSystemService(Context.DOWNLOAD_SERVICE) as DownloadManager
            dm.enqueue(req)
            Toast.makeText(this, "已开始后台下载：$fileName", Toast.LENGTH_SHORT).show()
        }

        requestNotificationPermissionWithZhGuide()
        resumePushServiceIfConfigured()
        checkForAppUpdateInBackground(false)

        val initialUrl = extractTargetUrl(intent)
        webView.loadUrl(initialUrl)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        webView.loadUrl(extractTargetUrl(intent))
    }

    private fun extractTargetUrl(intent: Intent?): String {
        return listOfNotNull(intent?.getStringExtra("target_url"), intent?.dataString)
            .firstOrNull { isMtgitOrigin(Uri.parse(it)) } ?: "$MTGIT_ORIGIN/"
    }

    private fun requestNotificationPermissionWithZhGuide() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            if (ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS)
                != PackageManager.PERMISSION_GRANTED
            ) {
                AlertDialog.Builder(this)
                    .setTitle("开启协同任务提醒")
                    .setMessage("为了在项目组长指派任务或催促今日设计进度时第一时间在手机通知栏提醒您，请在接下来的系统弹窗中点击“允许通知”。")
                    .setPositiveButton("去允许") { _, _ ->
                        notifPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
                    }
                    .setNegativeButton("暂不开启", null)
                    .show()
            }
        }
    }

    private fun resumePushServiceIfConfigured() {
        val prefs = getSharedPreferences("mtgit_prefs", Context.MODE_PRIVATE)
        val jsonUrl = prefs.getString("ntfy_json_url", null)
        val token = prefs.getString("ntfy_token", null)
        if (jsonUrl != null && isMtgitPushUrl(jsonUrl) && !token.isNullOrBlank()) {
            PushForegroundService.start(this, jsonUrl, token)
        }
    }

    fun checkForAppUpdateInBackground(manual: Boolean) {
        if (!updateBusy.compareAndSet(false, true)) {
            if (manual) Toast.makeText(this, "更新任务正在进行", Toast.LENGTH_SHORT).show()
            return
        }
        Thread {
            var conn: HttpURLConnection? = null
            var promptScheduled = false
            try {
                conn = (URL("$MTGIT_ORIGIN/api/client-updates/manifest").openConnection() as HttpURLConnection).apply {
                    requestMethod = "GET"
                    instanceFollowRedirects = false
                    connectTimeout = 10000
                    readTimeout = 10000
                    setRequestProperty("Cache-Control", "no-cache")
                }
                if (conn.responseCode != 200) {
                    if (manual) runOnUiThread { Toast.makeText(this, "检查更新失败，请稍后重试", Toast.LENGTH_SHORT).show() }
                    return@Thread
                }
                val raw = conn.inputStream.bufferedReader(Charsets.UTF_8).use { it.readText() }
                val root = JSONObject(raw)
                val androidObj = root.optJSONObject("android") ?: return@Thread
                if (!androidObj.optBoolean("available", false)) return@Thread

                val remoteCode = androidObj.optLong("versionCode", 0L)
                val remoteVersion = androidObj.optString("version", "")
                val notes = androidObj.optString("notesZh", "包含重要问题修复与性能优化。")
                val apkUrlRel = androidObj.optString("apkUrl", "")
                val apkSha = androidObj.optString("apkSha256", "")
                val apkSize = androidObj.optLong("apkSize", 0L)

                val pkgInfo = packageManager.getPackageInfo(packageName, 0)
                val localCode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                    pkgInfo.longVersionCode
                } else {
                    @Suppress("DEPRECATION")
                    pkgInfo.versionCode.toLong()
                }

                if (remoteCode > localCode && apkUrlRel.startsWith("/api/client-releases/download/") &&
                    apkSha.matches(Regex("[a-fA-F0-9]{64}")) && apkSize in 1L..(64L * 1024 * 1024)) {
                    val fullUrl = "$MTGIT_ORIGIN$apkUrlRel"
                    val sizeMb = String.format("%.2f MB", apkSize / (1024.0 * 1024.0))
                    promptScheduled = true
                    runOnUiThread {
                        if (isFinishing || isDestroyed) {
                            updateBusy.set(false)
                            return@runOnUiThread
                        }
                        var accepted = false
                        AlertDialog.Builder(this)
                            .setTitle("发现新版本 v$remoteVersion")
                            .setMessage("更新说明：\n$notes\n\n安装包大小：$sizeMb\n点击“立即自动升级”将直接在应用内下载并调起安装，无需跳转到浏览器寻找文件。")
                            .setPositiveButton("立即自动升级") { _, _ ->
                                accepted = true
                                downloadAndInstallApk(fullUrl, apkSha, apkSize, remoteVersion)
                            }
                            .setNegativeButton("稍后提醒", null)
                            .setOnDismissListener { if (!accepted) updateBusy.set(false) }
                            .show()
                    }
                } else if (manual) {
                    runOnUiThread { Toast.makeText(this, "当前已是最新版本", Toast.LENGTH_SHORT).show() }
                }
            } catch (_: Exception) {
                if (manual) runOnUiThread { Toast.makeText(this, "暂时无法连接更新服务器", Toast.LENGTH_SHORT).show() }
            } finally {
                conn?.disconnect()
                if (!promptScheduled) updateBusy.set(false)
            }
        }.start()
    }

    private fun downloadAndInstallApk(apkUrl: String, expectedSha256: String, expectedSize: Long, targetVersion: String) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O && !packageManager.canRequestPackageInstalls()) {
            updateBusy.set(false)
            val settings = Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:$packageName"))
            runCatching { startActivity(settings) }
            Toast.makeText(this, "请在系统设置中允许安装应用，返回后再次点击更新", Toast.LENGTH_LONG).show()
            return
        }
        val progressDialog = AlertDialog.Builder(this)
            .setTitle("正在下载更新 v$targetVersion")
            .setMessage("已下载 0%")
            .setCancelable(false)
            .show()

        Thread {
            var conn: HttpURLConnection? = null
            var downloadsVerified = false
            val updateDir = File(cacheDir, "updates")
            val apkFile = File(updateDir, "mtgit-update.apk")
            val temporary = File(updateDir, "mtgit-update.pending.apk")
            try {
                check(updateDir.isDirectory || updateDir.mkdirs()) { "无法创建更新目录" }

                conn = (URL(apkUrl).openConnection() as HttpURLConnection).apply {
                    requestMethod = "GET"
                    instanceFollowRedirects = false
                    connectTimeout = 15000
                    readTimeout = 60000
                }
                if (conn.responseCode != 200) {
                    throw RuntimeException("HTTP ${conn.responseCode}")
                }
                val digest = MessageDigest.getInstance("SHA-256")
                val buf = ByteArray(16 * 1024)
                var total = 0L
                var shownPercent = 0
                conn.inputStream.use { input ->
                    FileOutputStream(temporary).use { output ->
                        while (true) {
                            val read = input.read(buf)
                            if (read <= 0) break
                            total += read
                            check(total <= expectedSize) { "更新文件超过预计大小" }
                            output.write(buf, 0, read)
                            digest.update(buf, 0, read)
                            val percent = (100 * total / expectedSize).toInt()
                            if (percent > shownPercent) {
                                shownPercent = percent
                                runOnUiThread {
                                    if (progressDialog.isShowing) {
                                        progressDialog.setMessage(if (percent == 100) "正在校验安装包…" else "已下载 $percent%")
                                    }
                                }
                            }
                        }
                    }
                }
                val actualSha = digest.digest().joinToString("") { "%02x".format(it) }
                if (total != expectedSize || !actualSha.equals(expectedSha256, ignoreCase = true) || !matchesInstalledSigner(temporary)) {
                    throw RuntimeException("更新文件的大小、校验值或签名不匹配")
                }
                check(temporary.renameTo(apkFile)) { "无法保存已校验的安装包" }
                downloadsVerified = true
                runOnUiThread {
                    try {
                        if (isFinishing || isDestroyed) return@runOnUiThread
                        progressDialog.dismiss()
                        val apkUri = FileProvider.getUriForFile(this, "$packageName.fileprovider", apkFile)
                        val installIntent = Intent(Intent.ACTION_VIEW).apply {
                            setDataAndType(apkUri, "application/vnd.android.package-archive")
                            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                        }
                        startActivity(installIntent)
                    } catch (_: Exception) {
                        Toast.makeText(this, "无法启动系统安装器，请检查安装权限", Toast.LENGTH_LONG).show()
                    } finally {
                        updateBusy.set(false)
                    }
                }
            } catch (e: Exception) {
                runOnUiThread {
                    if (progressDialog.isShowing) progressDialog.dismiss()
                    Toast.makeText(this, "自动升级下载失败：${e.message}", Toast.LENGTH_LONG).show()
                }
            } finally {
                conn?.disconnect()
                temporary.delete()
                if (!downloadsVerified) updateBusy.set(false)
            }
        }.start()
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        if (webView.canGoBack()) {
            webView.goBack()
        } else {
            super.onBackPressed()
        }
    }

    @Suppress("DEPRECATION")
    private fun matchesInstalledSigner(file: File): Boolean {
        val flag = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            PackageManager.GET_SIGNING_CERTIFICATES
        } else {
            PackageManager.GET_SIGNATURES
        }
        val candidate = packageManager.getPackageArchiveInfo(file.absolutePath, flag) ?: return false
        if (candidate.packageName != packageName) return false
        val installed = packageManager.getPackageInfo(packageName, flag)
        fun signers(info: android.content.pm.PackageInfo): Set<android.content.pm.Signature> {
            return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                info.signingInfo?.apkContentsSigners?.toSet().orEmpty()
            } else {
                info.signatures?.toSet().orEmpty()
            }
        }
        val expected = signers(installed)
        return expected.isNotEmpty() && expected == signers(candidate)
    }

    private fun handleWebMessage(message: JSONObject) {
        val prefs = getSharedPreferences("mtgit_prefs", Context.MODE_PRIVATE)
        when (message.optString("action")) {
            "configurePush" -> {
                val url = message.optString("jsonUrl")
                val token = message.optString("token")
                if (!isMtgitPushUrl(url) || token.isBlank()) return
                prefs.edit().putString("ntfy_json_url", url).putString("ntfy_token", token).apply()
                PushForegroundService.start(this, url, token)
            }
            "clearPush" -> {
                prefs.edit().remove("ntfy_json_url").remove("ntfy_token").remove("ntfy_topic").apply()
                stopService(Intent(this, PushForegroundService::class.java))
            }
            "checkUpdate" -> checkForAppUpdateInBackground(true)
        }
    }
}
