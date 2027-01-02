package com.oxideswarm.control

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Verifies `:control` JVM test wiring, including real `org.json:json` (design 0130a §1).
 */
class ControlModuleSmokeTest {
    @Test
    fun orgJsonRunsOnJvmWithoutAndroidStubs() {
        val parsed = JSONObject("""{"ok":true,"module":"control"}""")
        assertTrue(parsed.getBoolean("ok"))
        assertEquals("control", parsed.getString("module"))
    }
}
