package com.oxideswarm.worker

import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element
import java.io.File
import javax.xml.parsers.DocumentBuilderFactory

/**
 * Verifies that both Android backup rule XML files exclude BOTH `worker_secure_tokens.xml`
 * (`sharedpref` + `device_sharedpref`) AND `worker_id` (`file` + `device_file`) across all three
 * sections (`<full-backup-content>`, `<cloud-backup>`, `<device-transfer>`) so neither secrets nor
 * a device's unique worker identity migrate to another phone (design 0128 AN2).
 */
class BackupRulesTest {

    private fun resolveXmlDir(): File {
        val candidates = listOf(
            File("src/main/res/xml"),
            File("app/src/main/res/xml"),
            File("packaging/android/app/app/src/main/res/xml"),
        )
        return candidates.firstOrNull { it.isDirectory }
            ?: throw AssertionError(
                "Could not locate src/main/res/xml from working directory ${File(".").absolutePath}",
            )
    }

    private fun collectExcludes(parent: Element): Set<Pair<String, String>> {
        val out = mutableSetOf<Pair<String, String>>()
        val nodes = parent.getElementsByTagName("exclude")
        for (i in 0 until nodes.length) {
            val el = nodes.item(i) as? Element ?: continue
            val domain = el.getAttribute("domain")
            val path = el.getAttribute("path")
            out.add(domain to path)
        }
        return out
    }

    private fun assertAllSensitiveExcludesPresent(sectionName: String, excludes: Set<Pair<String, String>>) {
        val required = listOf(
            "sharedpref" to "worker_secure_tokens.xml",
            "device_sharedpref" to "worker_secure_tokens.xml",
            "file" to "worker_id",
            "device_file" to "worker_id",
        )
        for (entry in required) {
            assertTrue(
                "Section <$sectionName> must exclude domain=${entry.first} path=${entry.second} (found: $excludes)",
                excludes.contains(entry),
            )
        }
    }

    @Test
    fun backupRulesAndDataExtractionRulesExcludeSecretsAndWorkerIdInAllThreeSections() {
        val xmlDir = resolveXmlDir()
        val factory = DocumentBuilderFactory.newInstance().apply {
            isNamespaceAware = true
        }

        // 1. backup_rules.xml -> <full-backup-content>
        val backupFile = File(xmlDir, "backup_rules.xml")
        assertTrue("Missing ${backupFile.path}", backupFile.isFile)
        val backupDoc = factory.newDocumentBuilder().parse(backupFile)
        val fullBackup = backupDoc.documentElement
        assertTrue(fullBackup.tagName == "full-backup-content")
        assertAllSensitiveExcludesPresent("full-backup-content", collectExcludes(fullBackup))

        // 2. data_extraction_rules.xml -> <cloud-backup> AND <device-transfer>
        val extractFile = File(xmlDir, "data_extraction_rules.xml")
        assertTrue("Missing ${extractFile.path}", extractFile.isFile)
        val extractDoc = factory.newDocumentBuilder().parse(extractFile)
        val root = extractDoc.documentElement
        assertTrue(root.tagName == "data-extraction-rules")

        val cloudBackup = root.getElementsByTagName("cloud-backup").item(0) as? Element
            ?: throw AssertionError("Missing <cloud-backup> section")
        val deviceTransfer = root.getElementsByTagName("device-transfer").item(0) as? Element
            ?: throw AssertionError("Missing <device-transfer> section")

        assertAllSensitiveExcludesPresent("cloud-backup", collectExcludes(cloudBackup))
        assertAllSensitiveExcludesPresent("device-transfer", collectExcludes(deviceTransfer))
    }
}
