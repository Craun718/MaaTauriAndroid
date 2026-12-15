package top.natsuu.mta.control

import org.junit.Assert.assertEquals
import org.junit.Test

class PrivilegedBackendsTest {
    @Test
    fun keepsEnabledPreferencesAndDefaultsToShizuku() {
        val backends = PrivilegedBackends(enableRoot = true, enableShizuku = true)

        assertEquals(listOf("shizuku", "root"), backends.enabled)
        assertEquals("root", backends.resolve("root"))
        assertEquals("shizuku", backends.resolve("shizuku"))
        assertEquals("shizuku", backends.resolve(null))
    }

    @Test
    fun resolvesAnUnavailablePreferenceToTheOnlyEnabledBackend() {
        val rootOnly = PrivilegedBackends(enableRoot = true, enableShizuku = false)
        val shizukuOnly = PrivilegedBackends(enableRoot = false, enableShizuku = true)

        assertEquals(listOf("root"), rootOnly.enabled)
        assertEquals("root", rootOnly.resolve("shizuku"))
        assertEquals("root", rootOnly.resolve(null))
        assertEquals(listOf("shizuku"), shizukuOnly.enabled)
        assertEquals("shizuku", shizukuOnly.resolve("root"))
    }
}
