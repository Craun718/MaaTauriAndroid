import groovy.json.JsonOutput
import groovy.json.JsonSlurper
import java.io.File
import java.util.Properties
import java.util.TreeMap
import org.gradle.api.tasks.PathSensitivity
import org.jetbrains.kotlin.gradle.dsl.JvmTarget
import com.android.build.api.dsl.ApplicationExtension

import top.natsuu.mta.kotlin.AgentRuntimeZip
import top.natsuu.mta.kotlin.InferenceBackend
import top.natsuu.mta.kotlin.PiProfileReader
import top.natsuu.mta.kotlin.PiLauncherIcon
import top.natsuu.mta.kotlin.PiSyncTask
import top.natsuu.mta.kotlin.VirtualDisplayOrientation

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("rust")
}

val tauriProperties = Properties().apply {
    val propFile = file("tauri.properties")
    if (propFile.exists()) {
        propFile.inputStream().use { load(it) }
    }
}

val localProperties = Properties().apply {
    val propFile = rootProject.file("local.properties")
    if (propFile.exists()) {
        propFile.inputStream().use { load(it) }
    }
}

val piProfilePath = providers.gradleProperty("pi.profile").orNull
    ?: localProperties.getProperty("pi.profile")?.trim()?.takeIf { it.isNotEmpty() }
    ?: System.getenv("PI_PROFILE")?.trim()?.takeIf { it.isNotEmpty() }
val piProfileFile = piProfilePath?.let { path ->
    val profile = rootProject.file(path)
    require(profile.isFile) { "pi.profile points at a missing file: ${profile.absolutePath}" }
    require(profile.extension.equals("toml", ignoreCase = true)) {
        "pi.profile must be a TOML file: ${profile.absolutePath}"
    }
    profile
}

val maaTauriAndroidAbi = rootProject.ext.get("maaTauriAndroidAbi") as? String
    ?: "arm64-v8a"

val piProfile = piProfileFile?.let { PiProfileReader.read(it, maaTauriAndroidAbi) }

// Match the resource identity shown in the app, including untagged builds.
// Only the standalone shell uses Tauri's MTA version as its package version.
val maaTauriAndroidVersionName = if (piProfile != null) {
    providers.environmentVariable("MTA_RESOURCE_TAG").orNull
        ?.trim()?.takeIf { it.isNotEmpty() } ?: "unknown"
} else {
    tauriProperties.getProperty("tauri.android.versionName", "1.0")
}

val piAssets = piProfile?.assets
val maaTauriAndroidResourceId = piProfile?.resourceId ?: "fixture"
val maaTauriAndroidAppName = piProfile?.appName ?: "MaaTauriAndroid"
val inferenceBackend = piProfile?.inferenceBackend
    ?: InferenceBackend.parse(providers.environmentVariable("MTA_INFERENCE_BACKEND").orElse("onnx").get())
val maaFrameworkPinFile = rootProject.file("../../../.maafwversion")
val maaFrameworkPin = maaFrameworkPinFile.readText().trim()
val defaultMaaDir = ".cache/maafw-android/$maaFrameworkPin/${inferenceBackend.id}"
val maaTauriAndroidMaaDir = piProfile?.maaDir ?: defaultMaaDir
val maaTauriAndroidVirtualDisplayOrientation = piProfile?.virtualDisplayOrientation
    ?: VirtualDisplayOrientation.Landscape
val maaTauriAndroidMaaDirPath = if (File(maaTauriAndroidMaaDir).isAbsolute) {
    File(maaTauriAndroidMaaDir).normalize()
} else {
    rootProject.file("../../..")
        .resolve(maaTauriAndroidMaaDir)
        .normalize()
}
val maaFrameworkOverride = providers.environmentVariable("MAAFW_VERSION").orNull?.trim().orEmpty()
require(maaFrameworkOverride.isEmpty() || maaFrameworkOverride == maaFrameworkPin) {
    "APK MaaFramework must match the Rust binding pin $maaFrameworkPin; got $maaFrameworkOverride"
}
val maaNativeAbiDir = maaTauriAndroidMaaDirPath.resolve(maaTauriAndroidAbi)
val maaNativeMarker = maaNativeAbiDir.resolve(".maafw-version")
val backendMarker = maaNativeAbiDir.resolve(".inference-backend")

val verifyMaaFramework = tasks.register("verifyMaaFramework") {
    val instructions = "Run python3 scripts/build_maafw.py --abi $maaTauriAndroidAbi --backend ${inferenceBackend.id}"
    doLast {
        require(maaNativeMarker.takeIf { it.isFile }?.readText()?.trim() == maaFrameworkPin &&
                backendMarker.takeIf { it.isFile }?.readText()?.trim() == inferenceBackend.id &&
                maaNativeAbiDir.resolve("libMaaFramework.so").isFile &&
                maaNativeAbiDir.resolve("lib${inferenceBackend.library}.so").isFile) {
            "Expected MaaFramework $maaFrameworkPin ${inferenceBackend.id} at $maaNativeAbiDir. $instructions"
        }
        require(maaNativeAbiDir.resolve("libopencv_world4.so").isFile) {
            "MaaFramework distribution is missing libopencv_world4.so at $maaNativeAbiDir. $instructions"
        }
        val onnx = maaNativeAbiDir.resolve("libonnxruntime.so").isFile
        val fastdeploy = maaNativeAbiDir.resolve("libfastdeploy_ppocr.so").isFile
        val ncnn = maaNativeAbiDir.resolve("libncnn.so").isFile
        require(if (inferenceBackend == InferenceBackend.ONNX) onnx && fastdeploy && !ncnn
                else ncnn && !onnx && !fastdeploy) {
            "$maaNativeAbiDir must contain only the selected inference backend. $instructions"
        }
    }
}
// Release signing comes from the packager's `[signing]` profile section so a single
// publisher keystore keeps upgrade signatures stable across builds; profiles without
// the section keep the previous behavior.
val piSigning = piProfile?.signing

val piGeneratedDir = layout.buildDirectory.dir("generated/piAssets")
val piRootDir = piGeneratedDir.map { it.dir("pi") }
val piPackedDir = piGeneratedDir.map { it.dir("packed") }
val agentPackedDir = piPackedDir.map { it.dir("agent") }

fun interfaceAgentCount(file: File): Int {
    val parsed = JsonSlurper().parse(file)
    require(parsed is Map<*, *>) { "interface.json must contain an object" }
    return when (val agents = parsed["agent"]) {
        null -> 0
        is List<*> -> agents.size
        else -> 1
    }
}

fun canonicalValue(value: Any?): Any? = when (value) {
    is Map<*, *> -> linkedMapOf<String, Any?>().apply {
        value.entries
            .map { entry -> entry.key.toString() to canonicalValue(entry.value) }
            .sortedBy { entry -> entry.first }
            .forEach { entry -> put(entry.first, entry.second) }
    }
    is List<*> -> value.map(::canonicalValue)
    else -> value
}

fun canonicalJson(value: Any?): String = JsonOutput.toJson(canonicalValue(value))

val preparePiArchive = if (piProfile != null) {
    // The pack set is resolved from interface.json by PiSyncTask, so a directory rename
    // upstream cannot silently produce an APK whose interface points at missing files.
    // pi_include adds project assets. Standard model roots are filtered by the selected backend.
    val syncPiAssets = tasks.register<PiSyncTask>("syncPiAssets") {
        group = "build"
        description = "Resolve the Project Interface pack set from interface.json and sync it"
        dependsOn("buildKotlinToolingMetadata")
        projectRoot.set(
            file(
                requireNotNull(piAssets) {
                    "No Project Interface configured; set pi.profile in local.properties or pass -Ppi.profile"
                },
            ),
        )
        extraEntries.set(piProfile.extraEntries)
        backend.set(inferenceBackend)
        if (inferenceBackend == InferenceBackend.NCNN) {
            modelConverter.set(rootProject.file("../../../scripts/convert_onnx_to_ncnn.py"))
            modelConverterRequirements.set(rootProject.file("../../../scripts/requirements-ncnn.txt"))
        }
        piProfile.mirrorchyanRid?.let { mirrorchyanRid.set(it) }
        destination.set(piRootDir)
        doLast {
            val interfaceFile = piRootDir.get().file("interface.json").asFile
            require(interfaceFile.isFile) {
                "The Project Interface profile did not produce interface.json"
            }
            val declaredAgents = interfaceAgentCount(interfaceFile)
            val configuredAgents = piProfile.agent?.runtimes?.size ?: 0
            require(declaredAgents == configuredAgents) {
                "interface.json declares $declaredAgents agents, but the TOML profile configures " +
                    "$configuredAgents runtime bundles"
            }
        }
    }

    tasks.register<Zip>("packPiArchive") {
        group = "build"
        description = "Pack the generated Project Interface tree into assets/pi.zip"
        dependsOn(syncPiAssets)
        from(piRootDir)
        destinationDirectory.set(piPackedDir)
        archiveFileName.set("pi.zip")
        includeEmptyDirs = false
    }
} else {
    tasks.register<Delete>("clearPiArchive") {
        group = "build"
        description = "Remove stale Project Interface assets when no profile is configured"
        delete(piPackedDir)
    }
}

val prepareAgentRuntime = if (piProfile?.agent != null) {
    tasks.register("prepareAgentRuntime") {
        group = "build"
        description = "Package trusted MaaFW Python agent runtimes and their descriptor"
        dependsOn(preparePiArchive)
        val agentProfile = requireNotNull(requireNotNull(piProfile).agent)
        val runtimes = agentProfile.runtimes
        inputs.property("abi", maaTauriAndroidAbi)
        inputs.property("maafwVersion", maaFrameworkPin)
        inputs.files(maaNativeMarker)
        // Legacy agent archives are checked against the upstream Agent libraries.
        val agentAbiDir = rootProject.file("../../../vendor/maa/android/$maaTauriAndroidAbi")
        inputs.files(agentAbiDir.resolve(".maafw-version"), AgentRuntimeZip.agentLibraries.map(agentAbiDir::resolve))
        inputs.property("timeoutMs", agentProfile.timeoutMs)
        runtimes.forEach { runtime -> inputs.file(runtime.bundle) }
        inputs.files(piRootDir)
        inputs.file(piPackedDir.map { it.file("pi.zip") })
        inputs.property("runtimeConfig", canonicalJson(runtimes.map { runtime ->
            linkedMapOf<String, Any?>(
                "args" to runtime.args,
                "env" to runtime.env,
                "exec" to runtime.exec,
                "executables" to runtime.executables,
                "workingDir" to runtime.workingDir,
            )
        }))
        outputs.dir(agentPackedDir)
        doLast {
            val packedRoot = piPackedDir.get().asFile
            val packedAgentRoot = packedRoot.resolve("agent").apply { mkdirs() }
            packedAgentRoot.listFiles()?.forEach { it.deleteRecursively() }
            val packedPiArchive = packedRoot.resolve("pi.zip")
            require(packedPiArchive.isFile) { "the packed Project Interface archive is missing" }

            val recordedVersion = maaNativeMarker.takeIf { it.isFile }?.readText()?.trim()
            require(recordedVersion == null || recordedVersion == maaFrameworkPin) {
                "APK native libraries record MaaFramework $recordedVersion; run scripts/setup.sh for $maaFrameworkPin"
            }
            val officialLibraries = agentAbiDir.takeIf {
                it.resolve(".maafw-version").takeIf { marker -> marker.isFile }?.readText()?.trim() == maaFrameworkPin
            }
            val descriptorRuntimes = runtimes.mapIndexed { index, runtime ->
                AgentRuntimeZip.validate(runtime.bundle, maaTauriAndroidAbi, maaFrameworkPin, officialLibraries)
                val target = packedAgentRoot.resolve("runtime-$index.zip")
                runtime.bundle.copyTo(target, overwrite = true)
                linkedMapOf<String, Any?>(
                    "args" to runtime.args,
                    "env" to TreeMap(runtime.env),
                    "exec" to runtime.exec,
                    "executables" to runtime.executables,
                    "interfaceIndex" to index,
                    "workingDir" to runtime.workingDir,
                )
            }
            val canonicalDescriptor = linkedMapOf<String, Any?>(
                "abi" to maaTauriAndroidAbi,
                "runtimes" to descriptorRuntimes,
                "schemaVersion" to 1,
                "timeoutMs" to agentProfile.timeoutMs,
            )
            packedAgentRoot.resolve("runtime.json")
                .writeText(JsonOutput.prettyPrint(JsonOutput.toJson(canonicalDescriptor)))
        }
    }
} else {
    tasks.register("clearAgentRuntime") {
        group = "build"
        description = "Remove stale agent assets when no Python runtime is configured"
        doLast {
            piPackedDir.get().asFile.resolve("agent").deleteRecursively()
        }
    }
}

val piLauncherIconResDir = layout.buildDirectory.dir("generated/piLauncherIcon")

val syncPiLauncherIcon = tasks.register("syncPiLauncherIcon") {
    group = "build"
    description = "Generate launcher icons from the Project Interface app icon"
    val outputDir = piLauncherIconResDir
    outputs.dir(outputDir)
    // Vite empties the dist on every app build; the dist refresh in doLast must
    // therefore never be skipped as up-to-date.
    outputs.upToDateWhen { false }
    dependsOn(preparePiArchive)
    if (piProfile != null) {
        inputs.files(piRootDir)
        doLast {
            val resRoot = outputDir.get().asFile.apply {
                deleteRecursively()
                mkdirs()
            }
            val icon = PiLauncherIcon.resolve(piRootDir.get().file("interface.json").asFile)
            if (icon != null) {
                PiLauncherIcon.generate(icon, resRoot)
                // The WebView startup placeholder and the favicon reference
                // /app-icon.png from the Vite dist, which the Tauri CLI packages
                // after Gradle finishes — refreshing the copy there keeps the
                // in-app startup icon identical to the launcher icon. The
                // relative walk is src-tauri/gen/android/app → repo root.
                val frontendDist = projectDir.resolve("../../../..").resolve("dist")
                if (frontendDist.isDirectory) {
                    PiLauncherIcon.writeWebAppIcon(icon, frontendDist.resolve("app-icon.png"))
                }
            }
        }
    } else {
        doLast {
            outputDir.get().asFile.deleteRecursively()
        }
    }
}

tasks.named("preBuild") {
    dependsOn(preparePiArchive, prepareAgentRuntime, syncPiLauncherIcon)
}

extensions.configure<ApplicationExtension> {
    compileSdk = 37
    ndkVersion = "29.0.14206865"
    namespace = "top.natsuu.mta"
    defaultConfig {
        manifestPlaceholders["usesCleartextTraffic"] = "false"
        applicationId = "top.natsuu.mta.$maaTauriAndroidResourceId"
        resValue("string", "app_name", maaTauriAndroidAppName)
        resValue("string", "main_activity_title", maaTauriAndroidAppName)
        minSdk = 28
        targetSdk = 36
        versionCode = tauriProperties.getProperty("tauri.android.versionCode", "1").toInt()
        versionName = maaTauriAndroidVersionName
        buildConfigField("String", "INFERENCE_LIBRARY", "\"${inferenceBackend.library}\"")
        buildConfigField("boolean", "ENABLE_ROOT", (piProfile?.enableRoot ?: true).toString())
        buildConfigField("boolean", "ENABLE_SHIZUKU", (piProfile?.enableShizuku ?: true).toString())
        buildConfigField(
            "String",
            "VIRTUAL_DISPLAY_ORIENTATION",
            "\"${maaTauriAndroidVirtualDisplayOrientation.name.lowercase()}\"",
        )

        ndk {
            abiFilters.add(maaTauriAndroidAbi)
        }

        externalNativeBuild {
            cmake {
                arguments += listOf("-DANDROID_STL=c++_shared")
            }
        }
    }
    if (piSigning != null) {
        signingConfigs {
            create("piProfile") {
                storeFile = File(piSigning.storeFile)
                storePassword = piSigning.storePassword
                keyAlias = piSigning.keyAlias
                keyPassword = piSigning.keyPassword
            }
        }
    }
    buildTypes {
        getByName("debug") {
            manifestPlaceholders["usesCleartextTraffic"] = "true"
            isDebuggable = true
            isJniDebuggable = true
            isMinifyEnabled = false
            packaging {
                jniLibs.keepDebugSymbols.add("*/$maaTauriAndroidAbi/*.so")
            }
        }
        getByName("release") {
            if (piSigning != null) {
                signingConfig = signingConfigs.getByName("piProfile")
            }
            isMinifyEnabled = true
            proguardFiles(
                *fileTree(".") { include("**/*.pro") }
                    .plus(getDefaultProguardFile("proguard-android-optimize.txt"))
                    .toList().toTypedArray()
            )
        }
    }
    buildFeatures {
        buildConfig = true
        aidl = true
        resValues = true
    }

    lint {
        checkReleaseBuilds = false
        abortOnError = false
    }

    packaging {
        // MaaFramework is reloaded from its file path by Rust; APK-internal
        // "!/lib/..." paths cannot be passed to ordinary dlopen().
        jniLibs.useLegacyPackaging = true
        jniLibs.pickFirsts.add("**/libc++_shared.so")
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    externalNativeBuild {
        cmake {
            path = file("src/main/native/CMakeLists.txt")
            version = "3.22.1"
        }
    }

    sourceSets {
        getByName("main") {
            jniLibs.directories.add(maaTauriAndroidMaaDirPath.absolutePath)
        }
    }

    androidResources {
        noCompress += "zip"
    }
}

extensions.configure<com.android.build.api.variant.ApplicationAndroidComponentsExtension> {
    onVariants { variant ->
        val variantName = variant.name.replaceFirstChar { it.uppercase() }
        tasks.matching { it.name == "merge${variantName}JniLibFolders" }.configureEach {
            dependsOn(verifyMaaFramework)
        }
        if (piProfile != null) {
            variant.sources.assets?.addStaticSourceDirectory(piPackedDir.get().asFile.absolutePath)
            // Generated launcher icons live at the variant level so they
            // override the committed Tauri defaults without touching tracked
            // res files. An interface without an icon leaves the directory
            // empty and the defaults win.
            variant.sources.res
                ?.addStaticSourceDirectory(piLauncherIconResDir.get().asFile.absolutePath)

            // AGP may keep the asset merge up-to-date when only files inside a
            // static source directory change. Declare the generated tree as a
            // task input as well, so Gradle fingerprints its contents directly.
            val mergeAssetsTaskName = "merge${variantName}Assets"
            tasks.matching { it.name == mergeAssetsTaskName }.configureEach {
                dependsOn(preparePiArchive, prepareAgentRuntime)
                inputs.dir(piPackedDir)
                    .withPropertyName("piPackedAssets")
                    .withPathSensitivity(PathSensitivity.NONE)
            }
            val mergeResourcesTaskName = "merge${variantName}Resources"
            tasks.matching { it.name == mergeResourcesTaskName }.configureEach {
                dependsOn(syncPiLauncherIcon)
                inputs.dir(piLauncherIconResDir)
                    .withPropertyName("piLauncherIconRes")
                    .withPathSensitivity(PathSensitivity.NONE)
            }
        }
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_17)
    }
}

rust {
    rootDirRel = "../../../"
    inferenceBackendId = inferenceBackend.id
}

dependencies {
    compileOnly(project(":hidden-api"))
    implementation("androidx.core:core:1.19.0")
    implementation("androidx.core:core-splashscreen:1.0.1")
    implementation("androidx.webkit:webkit:1.14.0")
    implementation("androidx.appcompat:appcompat:1.7.1")
    implementation("androidx.activity:activity-ktx:1.10.1")
    implementation("com.google.android.material:material:1.12.0")
    implementation("androidx.lifecycle:lifecycle-process:2.10.0")
    implementation("org.apache.commons:commons-compress:1.28.0")
    implementation("com.github.topjohnwu.libsu:core:6.0.0")
    implementation("dev.rikka.shizuku:api:13.1.5")
    implementation("dev.rikka.shizuku:provider:13.1.5")
    implementation("com.xzakota.hyper.notification:focus-api:1.4")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20250517")
    androidTestImplementation("androidx.test.ext:junit:1.1.4")
    androidTestImplementation("androidx.test.espresso:espresso-core:3.5.0")
}

apply(from = "tauri.build.gradle.kts")
