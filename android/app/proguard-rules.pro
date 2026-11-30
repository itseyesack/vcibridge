# JNI: the Rust core binds these by name (src/android.rs).
-keep class org.vcibridge.android.VciCore { native <methods>; }
-keep interface org.vcibridge.android.VciCore$LineSink { *; }
