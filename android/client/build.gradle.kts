// SPDX-License-Identifier: Apache-2.0
// Android pass-thru client: find an implementer, get consent, open a
// session and attach it to libpassthru.so (the J2534 C API, Rust crate in
// native/). Apps can link or dlopen libpassthru.so like any J2534 library.
plugins {
    id("com.android.library")
}

android {
    namespace = "org.vcibridge.passthru.client"
    compileSdk = 37
    defaultConfig {
        minSdk = 26
        consumerProguardFiles("consumer-rules.pro")
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

// The native client (crate passthru-client, feature c-api), built by
// cargo-ndk into src/main/jniLibs.
val repoRoot = projectDir.resolve("../..").canonicalFile
val cargoBuild = tasks.register<Exec>("cargoBuildClient") {
    description = "Builds libpassthru.so with scripts/build_android.sh"
    workingDir = repoRoot
    commandLine(
        "scripts/build_android.sh", "--package", "passthru-client", "--features", "c-api",
        "--out", projectDir.resolve("src/main/jniLibs").path,
    )
}
tasks.named("preBuild") { dependsOn(cargoBuild) }

dependencies {
    api(project(":spec"))
    implementation("androidx.core:core-ktx:1.19.1")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
}
