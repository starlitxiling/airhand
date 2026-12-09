package app.airhand.android.ui.terminal

import android.annotation.SuppressLint
import android.content.Context
import android.content.MutableContextWrapper
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.ViewGroup
import android.webkit.JavascriptInterface
import android.webkit.RenderProcessGoneDetail
import android.webkit.WebResourceRequest
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.annotation.RequiresApi
import app.airhand.android.BuildConfig
import org.json.JSONObject
import org.json.JSONTokener

/**
 * 显示远程终端的页面：xterm.js（`client/mobile-terminal/`，构建时和 xterm.js 一起拷进 assets/terminal，
 * 见 app/build.gradle.kts），和桌面控制台是同一个终端。消息的格式见那里的 terminal.js。
 *
 * 属于 [app.airhand.android.controller.TerminalSession]（整个应用一份），界面只是把它放进来、拿走：转屏、离开终端界面再回来，
 * 终端里显示的内容都还在。所以 Context 是可以换的（[MutableContextWrapper]）：放进界面时换成那个 Activity，拿走时换回应用。
 *
 * 不拿键盘焦点（[isFocusable] = false）：键盘在原生那边（[TerminalInputView]），页面里的 xterm 只负责显示和手势。
 * 都在主线程上用；[Listener] 也在主线程上调用。
 */
@SuppressLint("SetJavaScriptEnabled", "ViewConstructor")
class TerminalWebView(app: Context, fontSize: Int, private val listener: Listener) : WebView(MutableContextWrapper(app)) {
    interface Listener {
        /** 页面好了。`measured`：已经按页面的大小算过几列几行（还没放进界面时是 false） */
        fun onReady(cols: Int, rows: Int, measured: Boolean)

        /** 要发给终端的输入 */
        fun onData(data: String)

        /** 终端的大小（字符数）变了 */
        fun onSize(cols: Int, rows: Int)

        /** 显示了第 `term` 个终端到 `offset` 为止的输出 */
        fun onAck(term: Int, offset: Long)
        fun onTap()
        fun onLongPress()

        /** 双指缩放换了字号 */
        fun onFont(size: Int)
        fun onBell()

        /** 页面的进程没了（系统收回了内存、崩溃）：这个页面不能再用了 */
        fun onGone()
    }

    private val main = Handler(Looper.getMainLooper())
    private val appContext = app.applicationContext
    private var ready = false
    private var released = false

    /** 页面好之前要调用的（按顺序）：好了一起执行 */
    private val pending = ArrayList<String>()

    init {
        // 调试版可以用电脑上的 Chrome（chrome://inspect）看页面
        if (BuildConfig.DEBUG) setWebContentsDebuggingEnabled(true)
        setBackgroundColor(BACKGROUND)
        isFocusable = false
        isFocusableInTouchMode = false
        isLongClickable = false
        setOnLongClickListener { true }
        overScrollMode = OVER_SCROLL_NEVER
        isVerticalScrollBarEnabled = false
        isHorizontalScrollBarEnabled = false
        settings.apply {
            javaScriptEnabled = true
            // 只打开 file:///android_asset 里的页面（这个设置不管 assets）
            allowFileAccess = false
            allowContentAccess = false
            domStorageEnabled = false
            setSupportZoom(false)
            builtInZoomControls = false
            displayZoomControls = false
            // 字号由终端自己管：系统的字体大小设置不放大网页里的字（不然算出来的几列几行不对）
            textZoom = 100
            setSupportMultipleWindows(false)
            javaScriptCanOpenWindowsAutomatically = false
            cacheMode = WebSettings.LOAD_NO_CACHE
        }
        addJavascriptInterface(Bridge(), "AirhandAndroid")
        webViewClient = object : WebViewClient() {
            // 页面里没有链接要打开：一律不跳走
            override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean = true

            @RequiresApi(Build.VERSION_CODES.O)
            override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean {
                Log.w(TAG, "the terminal page's renderer is gone (crashed: ${detail.didCrash()})")
                if (!released) listener.onGone()
                return true
            }
        }
        loadUrl("file:///android_asset/terminal/index.html?font=$fontSize")
    }

    private inner class Bridge {
        /** 页面发来的消息（在 WebView 自己的线程上）：交给主线程 */
        @JavascriptInterface
        fun post(json: String) {
            main.post { if (!released) handle(json) }
        }
    }

    private fun handle(json: String) {
        val m = runCatching { JSONObject(json) }.getOrNull() ?: return
        when (m.optString("t")) {
            "ready" -> {
                ready = true
                pending.forEach { evaluateJavascript(it, null) }
                pending.clear()
                listener.onReady(m.optInt("cols"), m.optInt("rows"), m.optBoolean("measured"))
            }
            "data" -> m.optString("d").takeIf { it.isNotEmpty() }?.let(listener::onData)
            "size" -> listener.onSize(m.optInt("cols"), m.optInt("rows"))
            "ack" -> listener.onAck(m.optInt("term"), m.optLong("offset"))
            "tap" -> listener.onTap()
            "longPress" -> listener.onLongPress()
            "font" -> listener.onFont(m.optInt("size"))
            "bell" -> listener.onBell()
        }
    }

    /** 调用页面里的 `airhand.<fn>(args…)`。页面还没好时先记下来 */
    fun call(fn: String, vararg args: Any?) {
        if (released) return
        val script = "airhand.$fn(" + args.joinToString(",") { js(it) } + ")"
        if (ready) evaluateJavascript(script, null) else pending += script
    }

    /** 最近 `max` 行的文字（"复制文字"）。页面还没好时是空的 */
    fun copyText(max: Int, done: (String) -> Unit) {
        if (!ready || released) {
            done("")
            return
        }
        evaluateJavascript("airhand.copyText($max)") { r ->
            done(runCatching { JSONTokener(r).nextValue() as? String }.getOrNull() ?: "")
        }
    }

    /** 放进 `activity` 的界面（Compose 的 AndroidView 里）之前：之前在别的界面里的话先拿出来 */
    fun attach(activity: Context) {
        (parent as? ViewGroup)?.removeView(this)
        (context as MutableContextWrapper).baseContext = activity
    }

    /** 从界面里拿走（Activity 没了也不会被它拖住） */
    fun detach() {
        (parent as? ViewGroup)?.removeView(this)
        (context as MutableContextWrapper).baseContext = appContext
    }

    /** 会话结束了：页面不要了 */
    fun release() {
        if (released) return
        released = true
        pending.clear()
        detach()
        removeJavascriptInterface("AirhandAndroid")
        stopLoading()
        destroy()
    }

    companion object {
        private const val TAG = "airhand"

        /** 和页面的背景一样（index.html），页面出来之前不闪白 */
        const val BACKGROUND = 0xFF0B0D14.toInt()

        /** Kotlin 的值 → JS 字面量 */
        private fun js(v: Any?): String = when (v) {
            null -> "null"
            is Boolean, is Int, is Long -> v.toString()
            is JSONObject -> v.toString()
            else -> JSONObject.quote(v.toString())
        }
    }
}
