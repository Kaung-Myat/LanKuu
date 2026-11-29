plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

val releaseStorePath = providers.environmentVariable("LANKUU_ANDROID_KEYSTORE_PATH").orNull
val releaseStorePassword = providers.environmentVariable("LANKUU_ANDROID_STORE_PASSWORD").orNull
val releaseKeyAlias = providers.environmentVariable("LANKUU_ANDROID_KEY_ALIAS").orNull
val releaseKeyPassword = providers.environmentVariable("LANKUU_ANDROID_KEY_PASSWORD").orNull
val hasReleaseSigning = listOf(
    releaseStorePath,
    releaseStorePassword,
    releaseKeyAlias,
    releaseKeyPassword,
).all { !it.isNullOrBlank() }

dependencies {
    implementation("io.github.webrtc-sdk:android:150.7871.01")
    implementation("com.journeyapps:zxing-android-embedded:4.3.0")
    implementation("org.bouncycastle:bcprov-jdk18on:1.80")
}

android {
    namespace = "dev.lankuu.app"
    compileSdk = 36

    defaultConfig {
        applicationId = "dev.lankuu.app"
        minSdk = 29
        targetSdk = 36
        versionCode = 11
        versionName = "0.6.3"
    }

    signingConfigs {
        if (hasReleaseSigning) {
            create("release") {
                storeFile = file(releaseStorePath!!)
                storePassword = releaseStorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = signingConfigs.findByName("release")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
    }
}
