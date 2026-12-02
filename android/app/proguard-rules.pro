-keepattributes *Annotation*
-keep class com.mtgit.client.** { *; }
-keepclassmembers class com.mtgit.client.MainActivity$AndroidBridge {
    @android.webkit.JavascriptInterface <methods>;
}
