package top.natsuu.mta.kotlin

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class PiProfileReaderTest {
    @get:Rule
    val temporaryFolder = TemporaryFolder()

    @Test
    fun readsAgentRuntimeAndResolvesPathsFromTheProfileDirectory() {
        val profileDirectory = temporaryFolder.newFolder("profile")
        val assetsDirectory = temporaryFolder.newFolder("pi")
        val bundle = temporaryFolder.newFile("runtime.zip")
        val profile = profileDirectory.resolve("pi.toml").apply {
            writeText(
                """
                pi_assets = "../pi"
                resource_id = "game"
                app_name = "Game"
                maa_dir = "../vendor/maa/android"

                [agent]
                timeout_ms = 20_000

                [[agent.runtimes]]
                bundle = "../runtime.zip"
                exec = "python/bin/python3"
                executables = ["python/bin/python3"]
                args = ["-u"]
                working_dir = "{pi}"

                [agent.runtimes.env]
                PYTHONHOME = "{bundle}/python"
                """.trimIndent(),
            )
        }

        val result = PiProfileReader.read(profile)

        assertEquals(assetsDirectory.canonicalPath, result.assets)
        assertEquals("game", result.resourceId)
        assertEquals("Game", result.appName)
        assertTrue(result.enableRoot)
        assertTrue(result.enableShizuku)
        assertEquals("../vendor/maa/android", result.maaDir)
        assertEquals(InferenceBackend.ONNX, result.inferenceBackend)
        val agent = requireNotNull(result.agent)
        assertEquals(20_000L, agent.timeoutMs)
        assertEquals(bundle.canonicalFile, agent.runtimes.single().bundle)
        assertEquals("PYTHONHOME={bundle}/python", agent.runtimes.single().env.entries.single().toString())
    }

    @Test
    fun readsOnlyValidInferenceBackends() {
        val profile = temporaryFolder.newFile("inference.toml")
        profile.writeText("pi_assets = \".\"\ninference_backend = \"ncnn\"")
        assertEquals(InferenceBackend.NCNN, PiProfileReader.read(profile).inferenceBackend)

        profile.writeText("pi_assets = \".\"\ninference_backend = \"both\"")
        val error = runCatching { PiProfileReader.read(profile) }.exceptionOrNull()
        assertTrue(error is IllegalArgumentException && error.message.orEmpty().contains("inference_backend"))
    }

    @Test
    fun readsExplicitPrivilegedBackendFlags() {
        val profile = temporaryFolder.newFile("backends.toml")
        for ((root, shizuku) in listOf(true to true, true to false, false to true)) {
            profile.writeText(
                """
                pi_assets = "."
                enable_root = $root
                enable_shizuku = $shizuku
                """.trimIndent(),
            )

            val result = PiProfileReader.read(profile)
            assertEquals(root, result.enableRoot)
            assertEquals(shizuku, result.enableShizuku)
        }
    }

    @Test
    fun rejectsDisablingBothPrivilegedBackends() {
        val profile = temporaryFolder.newFile("disabled.toml")
        profile.writeText(
            """
            pi_assets = "."
            enable_root = false
            enable_shizuku = false
            """.trimIndent(),
        )

        val error = assertThrows(IllegalArgumentException::class.java) {
            PiProfileReader.read(profile)
        }
        assertTrue(error.message.orEmpty().contains("enable_root or enable_shizuku must be enabled"))
    }

    @Test
    fun rejectsNonBooleanPrivilegedBackendFlags() {
        val profile = temporaryFolder.newFile("invalid.toml")
        for ((key, value) in listOf("enable_root" to "\"false\"", "enable_shizuku" to "1")) {
            profile.writeText("pi_assets = \".\"\n$key = $value\n")

            val error = assertThrows(IllegalArgumentException::class.java) {
                PiProfileReader.read(profile)
            }
            assertTrue(error.message.orEmpty().contains("$key must be a boolean"))
        }
    }

    @Test
    fun resolvesAgentRuntimeAbiPlaceholders() {
        val profileDirectory = temporaryFolder.newFolder("profile")
        val arm64Bundle = temporaryFolder.newFile("runtime-arm64-v8a.zip")
        val x86Bundle = temporaryFolder.newFile("runtime-x86_64.zip")
        val profile = profileDirectory.resolve("pi.toml").apply {
            writeText(
                """
                pi_assets = "."
                resource_id = "game"

                [[agent.runtimes]]
                bundle = "../runtime-{abi}.zip"
                exec = "bin/python3"
                executables = ["bin/python3"]
                args = ["-u"]
                working_dir = "{pi}"

                [agent.runtimes.env]
                LD_LIBRARY_PATH = "{bundle}/lib/{abi}"
                """.trimIndent(),
            )
        }

        val arm64 = PiProfileReader.read(profile)
        val x86 = PiProfileReader.read(profile, "x86_64")
        val arm64Runtime = requireNotNull(arm64.agent).runtimes.single()
        val x86Runtime = requireNotNull(x86.agent).runtimes.single()

        assertEquals(arm64Bundle.canonicalFile, arm64Runtime.bundle)
        assertEquals(
            "LD_LIBRARY_PATH={bundle}/lib/arm64-v8a",
            arm64Runtime.env.entries.single().toString(),
        )
        assertEquals(x86Bundle.canonicalFile, x86Runtime.bundle)
        assertEquals(
            "LD_LIBRARY_PATH={bundle}/lib/x86_64",
            x86Runtime.env.entries.single().toString(),
        )
    }

    @Test
    fun rejectsApplicationIdUnsafeResourceIds() {
        val profile = temporaryFolder.newFile("pi.toml").apply {
            writeText("pi_assets = \".\"\nresource_id = \"../escape\"")
        }

        assertThrows(IllegalArgumentException::class.java) {
            PiProfileReader.read(profile)
        }
    }

    @Test
    fun rejectsBlankApplicationNames() {
        val profile = temporaryFolder.newFile("pi.toml").apply {
            writeText("pi_assets = \".\"\napp_name = \"\"")
        }

        assertThrows(IllegalArgumentException::class.java) {
            PiProfileReader.read(profile)
        }
    }

    @Test
    fun readsAndTrimsOptionalMirrorchyanRid() {
        val profile = temporaryFolder.newFile("pi.toml").apply {
            writeText(
                """
                pi_assets = "."
                resource_id = "game"
                mirrorchyan_rid = "  M9A  "
                """.trimIndent(),
            )
        }

        val result = PiProfileReader.read(profile)

        assertEquals("M9A", result.mirrorchyanRid)
    }

    @Test
    fun readsVirtualDisplayOrientationAndDefaultsToLandscape() {
        val portrait = temporaryFolder.newFile("portrait.toml").apply {
            writeText(
                """
                pi_assets = "."
                virtual_display_orientation = "portrait"
                """.trimIndent(),
            )
        }
        val omitted = temporaryFolder.newFile("omitted.toml").apply {
            writeText("pi_assets = \".\"")
        }

        assertEquals(
            VirtualDisplayOrientation.Portrait,
            PiProfileReader.read(portrait).virtualDisplayOrientation,
        )
        assertEquals(
            VirtualDisplayOrientation.Landscape,
            PiProfileReader.read(omitted).virtualDisplayOrientation,
        )
    }

    @Test
    fun rejectsUnknownVirtualDisplayOrientation() {
        val profile = temporaryFolder.newFile("pi.toml").apply {
            writeText(
                """
                pi_assets = "."
                virtual_display_orientation = "auto"
                """.trimIndent(),
            )
        }

        val error = assertThrows(IllegalArgumentException::class.java) {
            PiProfileReader.read(profile)
        }
        assertTrue(error.message.orEmpty().contains("landscape"))
    }

    @Test
    fun leavesMirrorchyanRidUnsetWhenOmittedFromTheProfile() {
        val profile = temporaryFolder.newFile("pi.toml").apply {
            writeText("pi_assets = \".\"\nresource_id = \"game\"")
        }

        val result = PiProfileReader.read(profile)

        assertNull(result.mirrorchyanRid)
    }

    @Test
    fun rejectsBlankMirrorchyanRid() {
        val profile = temporaryFolder.newFile("pi.toml").apply {
            writeText("pi_assets = \".\"\nresource_id = \"game\"\nmirrorchyan_rid = \"   \"")
        }

        assertThrows(IllegalArgumentException::class.java) {
            PiProfileReader.read(profile)
        }
    }

    @Test
    fun readsPiIncludeAsExtraEntriesRatherThanAnAllowList() {
        val profile = temporaryFolder.newFile("pi.toml").apply {
            writeText(
                """
                pi_assets = "."
                resource_id = "game"
                pi_include = ["assets/extra.png"]
                """.trimIndent(),
            )
        }

        val result = PiProfileReader.read(profile)

        assertEquals(listOf("assets/extra.png"), result.extraEntries)
    }

    @Test
    fun stillRejectsTheExcludeList() {
        // The derived pack set cannot be pruned, so pi_exclude would be a no-op pretending
        // to be a filter.
        val profile = temporaryFolder.newFile("pi.toml").apply {
            writeText(
                """
                pi_assets = "."
                resource_id = "game"
                pi_exclude = ["resource/announcement/*.md"]
                """.trimIndent(),
            )
        }

        val error = assertThrows(IllegalArgumentException::class.java) {
            PiProfileReader.read(profile)
        }
        assertTrue(error.message.orEmpty().contains("pi_exclude"))
    }

    @Test
    fun readsSigningAndFallsBackToTheStorePassword() {
        val profileDirectory = temporaryFolder.newFolder("profile")
        val keystore = temporaryFolder.newFile("release.jks")
        val profile = profileDirectory.resolve("pi.toml").apply {
            writeText(
                """
                pi_assets = "."
                resource_id = "game"

                [signing]
                store_file = "../release.jks"
                store_password = "store-secret"
                key_alias = "mta"
                """.trimIndent(),
            )
        }

        val signing = requireNotNull(PiProfileReader.read(profile).signing)

        assertEquals(keystore.canonicalFile.absolutePath, signing.storeFile)
        assertEquals("store-secret", signing.storePassword)
        assertEquals("mta", signing.keyAlias)
        assertEquals("store-secret", signing.keyPassword)
    }

    @Test
    fun readsSigningWithAnAbsoluteKeystoreAndExplicitKeyPassword() {
        val keystore = temporaryFolder.newFile("release.jks")
        val profile = temporaryFolder.newFile("pi.toml").apply {
            writeText(
                """
                pi_assets = "."
                resource_id = "game"

                [signing]
                store_file = "${keystore.canonicalPath}"
                store_password = "store-secret"
                key_alias = "mta"
                key_password = "key-secret"
                """.trimIndent(),
            )
        }

        val signing = requireNotNull(PiProfileReader.read(profile).signing)

        assertEquals(keystore.canonicalFile.absolutePath, signing.storeFile)
        assertEquals("key-secret", signing.keyPassword)
    }

    @Test
    fun rejectsSigningKeystorePathsThatDoNotExist() {
        val profileDirectory = temporaryFolder.newFolder("profile")
        val profile = profileDirectory.resolve("pi.toml").apply {
            writeText(
                """
                pi_assets = "."
                resource_id = "game"

                [signing]
                store_file = "../missing.jks"
                store_password = "store-secret"
                key_alias = "mta"
                """.trimIndent(),
            )
        }

        val error = assertThrows(IllegalArgumentException::class.java) {
            PiProfileReader.read(profile)
        }
        assertTrue(error.message.orEmpty().contains("signing keystore does not exist"))
    }
}
