// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// nucleus-android: a database inside an Android app (PLAN.md §M14.23) —
// the engine (libnucleus_android.so, from build-native.sh) and the Java
// driver (drivers/java, its sources built in) with a Kotlin entry.
plugins {
    id("com.android.library")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "org.nucleusdb.android"
    compileSdk = 36

    defaultConfig {
        minSdk = 26
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
        consumerProguardFiles("consumer-rules.pro")
    }

    // The Java driver, as it is: beside this one in nucleus's repository
    // (drivers/java), within it in its own (nucleus-android: java/).
    val javaDriver = listOf("../java/src", "../../java/src").first { file(it).isDirectory }

    sourceSets {
        getByName("main") {
            java.srcDir("$javaDriver/main/java")
            jniLibs.srcDir("../../../target/android/jniLibs")
            // The licence notices (build-native.sh puts them there).
            resources.srcDir("../../../target/android/notices")
        }
        getByName("androidTest") {
            // The Java driver's conformance cases, run on the database inside.
            java.srcDir("$javaDriver/test/java")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    packaging {
        jniLibs.useLegacyPackaging = false
    }
}

kotlin {
    jvmToolchain(17)
}

// The JDBC driver (org.nucleusdb.jdbc) is the JDK's java.sql, which
// Android's has only in part: left out here.
tasks.withType<JavaCompile>().configureEach {
    exclude("org/nucleusdb/jdbc/**")
}

dependencies {
    androidTestImplementation("androidx.test:runner:1.6.2")
    androidTestImplementation("androidx.test.ext:junit:1.2.1")
    androidTestImplementation("junit:junit:4.13.2")
}
