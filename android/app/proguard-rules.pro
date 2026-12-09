# Rust 核心按名字找 JNI 方法（Java_app_airhand_android_core_Native_*）
-keep class app.airhand.android.core.Native { *; }
-keepclasseswithmembernames class * {
    native <methods>;
}

# 远程终端的页面按名字调用原生的方法（AirhandAndroid.post，见 ui/terminal/TerminalWebView.kt）
-keepclassmembers class * {
    @android.webkit.JavascriptInterface <methods>;
}
