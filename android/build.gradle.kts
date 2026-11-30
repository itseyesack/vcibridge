// VCI Bridge for Android. Design: docs/ANDROID_PASSTHRU.md.
// AGP 9 compiles Kotlin itself; the Compose compiler plugin's version is the
// Kotlin version.
plugins {
    id("com.android.application") version "9.2.1" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.4.21" apply false
}
