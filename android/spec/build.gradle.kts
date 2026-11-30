// SPDX-License-Identifier: Apache-2.0
// Android pass-thru spec: the binder interface and constants shared by
// implementers and clients. Protocol: PROTOCOL.md.
plugins {
    id("com.android.library")
}

android {
    namespace = "org.vcibridge.passthru"
    compileSdk = 37
    defaultConfig { minSdk = 26 }
    buildFeatures { aidl = true }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}
