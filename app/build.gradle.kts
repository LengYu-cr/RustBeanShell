plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.compose.compiler)
}

android {
    namespace = "me.lengyu.rbsh"
    compileSdk = 37

    defaultConfig {
        applicationId = "me.lengyu.rbsh"
        minSdk = 28
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0"

        ndk {
            // 后续 rust2so 产物只放这两个 ABI：真机 arm64 + 模拟器 x86_64
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    buildTypes {
        debug {
            isMinifyEnabled = false
        }
        release {
            isMinifyEnabled = false
            // 复用 debug keystore（~/.android/debug.keystore），
            // 这样 release 包能直接覆盖安装到已装 debug 包的设备上，不用先卸载。
            signingConfig = signingConfigs.getByName("debug")
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
        }
        // 性能对比专用：与 release 一样不可调试（CheckJNI 关闭），
        // 但并入 debug 源集里的自检接收器，用来在真机上跑耗时用例。
        create("bench") {
            isMinifyEnabled = false
            signingConfig = signingConfigs.getByName("debug")
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
            matchingFallbacks += listOf("release")
        }
    }

    sourceSets {
        getByName("bench") {
            java.srcDir("src/debug/java")
            kotlin.srcDir("src/debug/java")
            manifest.srcFile("src/debug/AndroidManifest.xml")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
        buildConfig = true
    }

    packaging {
        resources {
            excludes += "/META-INF/{AL2.0,LGPL2.1}"
        }
    }
}

dependencies {
    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.activity.compose)
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.ui)
    implementation(libs.androidx.ui.graphics)
    implementation(libs.androidx.material3)
    implementation(libs.androidx.lifecycle.runtime.ktx)
    implementation(libs.androidx.lifecycle.viewmodel.ktx)
    implementation(libs.androidx.lifecycle.viewmodel.compose)
    // 运行时生成子类（P0-0 验证，方案见 RBSH_SUBCLASS_BRIDGE.md）
    implementation(files("libs/dexmaker-2.28.5.jar"))
    implementation(files("libs/dalvik-dx-9.0.0_r3.jar"))
}
