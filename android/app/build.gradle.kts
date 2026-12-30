import java.io.File

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
    id("org.jetbrains.kotlin.plugin.serialization")
}

fun resolveWorkspaceVersion(): String {
    val envVer = System.getenv("UNBEZEL_APP_VERSION")?.trim().orEmpty()
    if (envVer.isNotEmpty()) return envVer.removePrefix("v").removePrefix("V")

    val cargoToml = rootProject.file("../Cargo.toml")
    if (cargoToml.isFile) {
        var inWorkspacePackage = false
        for (line in cargoToml.readLines()) {
            val trimmed = line.trim()
            if (trimmed.startsWith("[")) {
                inWorkspacePackage = trimmed == "[workspace.package]"
            } else if (inWorkspacePackage && trimmed.startsWith("version")) {
                val match = Regex("""version\s*=\s*"([^"]+)"""").find(trimmed)
                if (match != null) return match.groupValues[1]
            }
        }
    }
    return "0.1.0"
}

fun resolveVersionCode(versionName: String): Int {
    val envCode = System.getenv("UNBEZEL_VERSION_CODE")?.trim()?.toIntOrNull()
    if (envCode != null && envCode > 0) return envCode

    val core = versionName.substringBefore("-")
    val parts = core.split(".").map { it.toIntOrNull() ?: 0 }
    val major = parts.getOrElse(0) { 0 }
    val minor = parts.getOrElse(1) { 0 }
    val patch = parts.getOrElse(2) { 0 }
    return (major * 10_000 + minor * 100 + patch).coerceAtLeast(1)
}

val resolvedVersionName = resolveWorkspaceVersion()
val resolvedVersionCode = resolveVersionCode(resolvedVersionName)

val releaseKeystorePath = System.getenv("ANDROID_KEYSTORE_PATH")?.trim().orEmpty()
val hasReleaseKeystore = releaseKeystorePath.isNotEmpty() && File(releaseKeystorePath).isFile

val syncUnbezelLicenses by tasks.registering(Sync::class) {
    from(rootProject.file("..")) {
        include("LICENSE", "NOTICE")
    }
    from(rootProject.file("../assets/brand/BRAND-LICENSE.txt"))
    into(layout.buildDirectory.dir("generated/unbezelLicenses"))
}

tasks.named("preBuild") { dependsOn(syncUnbezelLicenses) }

android {
    sourceSets.getByName("main").assets.srcDir(layout.buildDirectory.dir("generated/unbezelLicenses"))
    namespace = "com.yomage.unbezel"
    compileSdk = 36

    defaultConfig {
        applicationId = "com.yomage.unbezel"
        minSdk = 26
        targetSdk = 35
        versionCode = resolvedVersionCode
        versionName = resolvedVersionName

        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    signingConfigs {
        if (hasReleaseKeystore) {
            create("release") {
                storeFile = File(releaseKeystorePath)
                storePassword = System.getenv("ANDROID_KEYSTORE_PASSWORD") ?: ""
                keyAlias = System.getenv("ANDROID_KEY_ALIAS") ?: ""
                keyPassword = System.getenv("ANDROID_KEY_PASSWORD")
                    ?: System.getenv("ANDROID_KEYSTORE_PASSWORD")
                    ?: ""
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = if (hasReleaseKeystore) {
                signingConfigs.getByName("release")
            } else {
                // Keep APK installable when release keystore secrets are not yet configured.
                signingConfigs.getByName("debug")
            }
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
        }
    }

    lint {
        abortOnError = false
    }

    buildFeatures {
        compose = true
        buildConfig = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2025.04.01")
    implementation(composeBom)
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-graphics")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended")
    implementation("androidx.activity:activity-compose:1.10.1")
    implementation("org.jetbrains.kotlinx:kotlinx-serialization-json:1.8.0")
    debugImplementation("androidx.compose.ui:ui-tooling")

    implementation("androidx.core:core-ktx:1.15.0")
    implementation("androidx.appcompat:appcompat:1.7.0")
    implementation("com.google.android.material:material:1.12.0")
    implementation("androidx.activity:activity-ktx:1.10.1")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.robolectric:robolectric:4.14.1")
}

// CI prefetches and verifies all instrumented SDKs before launching the test JVM.
providers.environmentVariable("ROBOLECTRIC_SDK_DIR").orNull?.let { sdkDir ->
    tasks.withType<Test>().configureEach {
        inputs.dir(sdkDir)
        systemProperty("robolectric.offline", "true")
        systemProperty("robolectric.dependency.dir", sdkDir)
    }
}
