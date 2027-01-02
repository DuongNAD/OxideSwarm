package com.oxideswarm.control.bridge

import com.oxideswarm.control.api.ConnectionVia
import com.oxideswarm.control.api.ControlErrorKind
import com.oxideswarm.control.api.ControlResult
import com.oxideswarm.control.api.EnrollState
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File

/**
 * JVM unit tests verifying [EnvelopeParser] against every golden JSON envelope file exported by
 * `crates/control_bridge/tests/data/envelopes/` plus malformed inputs and [JniControlApi] key
 * zeroing (design 0130a §6).
 */
class EnvelopeParserTest {
    private fun findGoldenEnvelopesDir(): File {
        var dir: File? = File(".").canonicalFile
        while (dir != null) {
            val candidate = File(dir, "crates/control_bridge/tests/data/envelopes")
            if (candidate.isDirectory) {
                return candidate
            }
            dir = dir.parentFile
        }
        throw AssertionError(
            "Could not locate crates/control_bridge/tests/data/envelopes from ${File(".").canonicalPath}",
        )
    }

    private fun readGolden(name: String): String =
        File(findGoldenEnvelopesDir(), name).readText(Charsets.UTF_8)

    @Test
    fun parsesAll32GoldenEnvelopeFilesAndMatchesHandoverShape() {
        val dir = findGoldenEnvelopesDir()
        val files = dir.listFiles { f -> f.isFile && f.name.endsWith(".json") }
            ?.map { it.name }
            ?.sorted()
            ?: emptyList()
        assertEquals("Expected all 32 golden envelope JSON files", 32, files.size)

        val expectedFiles = setOf(
            "err_auth_failed.json",
            "err_connection_failed.json",
            "err_incompatible_version.json",
            "err_internal.json",
            "err_invalid_input.json",
            "err_not_unlocked.json",
            "err_refused_with_handover.json",
            "err_timeout.json",
            "ok_approved_member.json",
            "ok_cancel_task.json",
            "ok_cluster_status.json",
            "ok_cluster_status_handover.json",
            "ok_created_invite.json",
            "ok_enroll_cancelled.json",
            "ok_enroll_connecting.json",
            "ok_enroll_enrolled.json",
            "ok_enroll_failed.json",
            "ok_enroll_idle.json",
            "ok_enroll_pending.json",
            "ok_identity.json",
            "ok_invite_revoked.json",
            "ok_invites_list.json",
            "ok_member_renamed.json",
            "ok_member_revoked.json",
            "ok_members_list.json",
            "ok_parsed_invite.json",
            "ok_pending_enrollments.json",
            "ok_rejected_enrollment.json",
            "ok_reset_connection.json",
            "ok_update_target.json",
            "ok_worker_id_released.json",
            "ok_workers_list.json",
        )
        assertEquals("Golden file set changed; update EnvelopeParserTest", expectedFiles, files.toSet())

        // Error envelopes (all 8 ControlErrorKind variants)
        val errCases = listOf(
            "err_auth_failed.json" to ControlErrorKind.AUTH_FAILED,
            "err_connection_failed.json" to ControlErrorKind.CONNECTION_FAILED,
            "err_incompatible_version.json" to ControlErrorKind.INCOMPATIBLE_VERSION,
            "err_internal.json" to ControlErrorKind.INTERNAL,
            "err_invalid_input.json" to ControlErrorKind.INVALID_INPUT,
            "err_not_unlocked.json" to ControlErrorKind.NOT_UNLOCKED,
            "err_refused_with_handover.json" to ControlErrorKind.REFUSED,
            "err_timeout.json" to ControlErrorKind.TIMEOUT,
        )
        var errHandover: com.oxideswarm.control.api.HandoverUpdate? = null
        for ((fileName, expectedKind) in errCases) {
            val res = EnvelopeParser.parseClusterStatus(readGolden(fileName))
            assertTrue("Expected Err for $fileName, got $res", res is ControlResult.Err)
            val err = res as ControlResult.Err
            assertEquals("Wrong kind for $fileName", expectedKind, err.kind)
            assertTrue("Empty message for $fileName", err.message.isNotBlank())
            if (fileName == "err_refused_with_handover.json") {
                errHandover = err.handover
                assertNotNull(errHandover)
                assertEquals("192.0.2.10:8088", errHandover!!.oldMasterAddr)
                assertEquals("192.0.2.20:8088", errHandover.newMasterAddr)
                assertEquals(2L, errHandover.epoch)
                assertEquals(listOf("192.0.2.20:8088", "iroh://sample-ticket"), errHandover.allAddrs)
            } else {
                assertNull("Unexpected handover on $fileName", err.handover)
            }
        }

        // Identity & connection helpers
        val id = EnvelopeParser.parseIdentity(readGolden("ok_identity.json")) as ControlResult.Ok
        assertEquals("11".repeat(32), id.data.publicKeyHex)
        assertEquals("0123456789abcdef", id.data.memberId)
        assertEquals("1111-2222-3333-4444", id.data.fingerprint)
        assertNull(id.meta)

        val reset = EnvelopeParser.parseResetConnection(readGolden("ok_reset_connection.json")) as ControlResult.Ok
        assertTrue(reset.data)

        val updated = EnvelopeParser.parseUpdateTarget(readGolden("ok_update_target.json")) as ControlResult.Ok
        assertTrue(updated.data)

        // Cluster status (normal + handover)
        val status = EnvelopeParser.parseClusterStatus(readGolden("ok_cluster_status.json")) as ControlResult.Ok
        assertEquals(12, status.data.totalTasks)
        assertEquals(2, status.data.pendingTasks)
        assertEquals(3, status.data.runningTasks)
        assertEquals(6, status.data.completedTasks)
        assertEquals(1, status.data.failedTasks)
        assertEquals(0, status.data.cancelledTasks)
        assertEquals(4096L, status.data.activeBytes)
        assertEquals(268435456L, status.data.maxActiveBytes)
        assertEquals(1, status.data.workers.size)
        val w = status.data.workers[0]
        assertEquals("gpu-rig", w.name)
        assertEquals(16, w.cpuCores)
        assertEquals(32768L, w.ramMb)
        assertTrue(w.hasGpu)
        assertFalse(w.isSimulatedGpu)
        assertEquals("RTX 4070", w.gpuDeviceName)
        assertEquals(12288L, w.vramMb!!)
        assertTrue(w.hasCuda)
        assertTrue(w.hasBlender)
        assertEquals("4.5.4", w.blenderVersion)
        assertEquals(listOf("zone:lab"), w.tags)
        assertEquals("Android 14", w.mobileOsVersion)
        assertEquals("Snapdragon 8 Gen 2", w.mobileSocModel)
        assertEquals(85, w.mobileBatteryPct!!)
        assertEquals(true, w.mobileIsCharging!!)
        assertEquals(false, w.mobileThermalThrottled!!)
        assertEquals(ConnectionVia.LAN, status.meta?.via)
        assertEquals("192.0.2.10:8088", status.meta?.connectedAddr)

        val statusHo = EnvelopeParser.parseClusterStatus(readGolden("ok_cluster_status_handover.json")) as ControlResult.Ok
        assertEquals(ConnectionVia.P2P, statusHo.meta?.via)
        assertEquals("iroh://sample-ticket", statusHo.meta?.connectedAddr)
        assertEquals("ok.meta.handover must match err.handover", errHandover, statusHo.meta?.handover)
        assertEquals(errHandover, statusHo.handoverUpdate)

        // Workers, tasks, invites, enrollments, members
        val workers = EnvelopeParser.parseWorkersList(readGolden("ok_workers_list.json")) as ControlResult.Ok
        assertEquals(status.data.workers, workers.data)

        val cancelled = EnvelopeParser.parseCancelTask(readGolden("ok_cancel_task.json")) as ControlResult.Ok
        assertEquals("77697265-0000-4000-8000-000000000002", cancelled.data.taskId)
        assertTrue(cancelled.data.cancelled)

        val createdInv = EnvelopeParser.parseCreatedInvite(readGolden("ok_created_invite.json")) as ControlResult.Ok
        assertEquals("0102030405060708", createdInv.data.inviteId)
        assertEquals("oxs1-invite:SAMPLE", createdInv.data.inviteToken)
        assertEquals(listOf("worker"), createdInv.data.roles)
        assertEquals("iroh://sample-ticket", createdInv.data.p2pTicket)

        val invites = EnvelopeParser.parseInvitesList(readGolden("ok_invites_list.json")) as ControlResult.Ok
        assertEquals(1, invites.data.size)
        assertEquals(1, invites.data[0].usesRemaining)
        assertFalse(invites.data[0].revoked)

        val revInv = EnvelopeParser.parseInviteRevoked(readGolden("ok_invite_revoked.json")) as ControlResult.Ok
        assertEquals("0102030405060708", revInv.data.inviteId)

        val pending = EnvelopeParser.parsePendingEnrollments(readGolden("ok_pending_enrollments.json")) as ControlResult.Ok
        assertEquals(1, pending.data.size)
        assertEquals("aabbccdd", pending.data[0].pendingId)
        assertEquals("laptop", pending.data[0].name)
        assertEquals("macos", pending.data[0].os)
        assertEquals("aarch64", pending.data[0].arch)

        val approved = EnvelopeParser.parseApprovedMember(readGolden("ok_approved_member.json")) as ControlResult.Ok
        assertEquals("fedcba9876543210", approved.data.memberId)

        val rejected = EnvelopeParser.parseRejectedEnrollment(readGolden("ok_rejected_enrollment.json")) as ControlResult.Ok
        assertEquals("aabbccdd", rejected.data.pendingId)

        val members = EnvelopeParser.parseMembersList(readGolden("ok_members_list.json")) as ControlResult.Ok
        assertEquals(1, members.data.size)
        assertEquals("0123456789abcdef", members.data[0].id)
        assertEquals("owner-phone", members.data[0].name)
        assertEquals(listOf("admin", "client"), members.data[0].roles)
        assertEquals(1767225600L, members.data[0].enrolledAt!!)
        assertEquals(1767225700L, members.data[0].lastSeen!!)
        assertEquals("0102030405060708", members.data[0].viaInvite)

        val revoked = EnvelopeParser.parseRevokeOutcome(readGolden("ok_member_revoked.json")) as ControlResult.Ok
        assertEquals(2, revoked.data.disconnectedSessions)

        val renamed = EnvelopeParser.parseRenameOutcome(readGolden("ok_member_renamed.json")) as ControlResult.Ok
        assertEquals("work-laptop", renamed.data.name)

        val released = EnvelopeParser.parseWorkerIdReleased(readGolden("ok_worker_id_released.json")) as ControlResult.Ok
        assertEquals("77697265-0000-4000-8000-000000000001", released.data.workerId)

        val parsedInvite = EnvelopeParser.parseParsedInvite(readGolden("ok_parsed_invite.json")) as ControlResult.Ok
        assertEquals("192.0.2.10:8088", parsedInvite.data.master)
        assertTrue(parsedInvite.data.hasTicket)
        assertTrue(parsedInvite.data.grantsAdmin)
        assertFalse(parsedInvite.data.expired)

        // All 6 enroll states
        assertEquals(
            EnrollState.Idle,
            (EnvelopeParser.parseEnrollState(readGolden("ok_enroll_idle.json")) as ControlResult.Ok).data,
        )
        assertEquals(
            EnrollState.Connecting,
            (EnvelopeParser.parseEnrollState(readGolden("ok_enroll_connecting.json")) as ControlResult.Ok).data,
        )
        assertEquals(
            EnrollState.Cancelled,
            (EnvelopeParser.parseEnrollState(readGolden("ok_enroll_cancelled.json")) as ControlResult.Ok).data,
        )
        val ep = (EnvelopeParser.parseEnrollState(readGolden("ok_enroll_pending.json")) as ControlResult.Ok)
            .data as EnrollState.Pending
        assertEquals("123456", ep.pairingCode)
        assertEquals(ConnectionVia.LAN, ep.via)

        val ee = (EnvelopeParser.parseEnrollState(readGolden("ok_enroll_enrolled.json")) as ControlResult.Ok)
            .data as EnrollState.Enrolled
        assertEquals("0123456789abcdef", ee.memberId)
        assertEquals("192.0.2.10:8088", ee.lanAddr)
        assertEquals("iroh://sample-ticket", ee.p2pTicket)

        val ef = (EnvelopeParser.parseEnrollState(readGolden("ok_enroll_failed.json")) as ControlResult.Ok)
            .data as EnrollState.Failed
        assertEquals(ControlErrorKind.AUTH_FAILED, ef.errorKind)
        assertEquals("invite has expired", ef.message)
    }

    @Test
    fun malformedAndNullFieldsReturnInternalErrorWithoutThrowing() {
        val badInputs = listOf(
            null,
            "",
            "   ",
            "{not json",
            "{}",
            """{"ok":true}""",
            """{"ok":true,"data":{}}""",
            """{"ok":true,"data":{"state":"bogus"}}""",
        )
        for (raw in badInputs) {
            val res = EnvelopeParser.parseEnrollState(raw)
            assertTrue("Expected Err for '$raw', got $res", res is ControlResult.Err)
            assertEquals(ControlErrorKind.INTERNAL, (res as ControlResult.Err).kind)
        }

        // Explicit JSON null on optional string fields must map to Kotlin null, never "null".
        val memberWithNulls = """
            {"ok":true,"data":[{"id":"abcd","name":"n","public_key_hex":"${"11".repeat(32)}",
            "fingerprint":"1111","roles":["client"],"enrolled_at":null,"last_seen":null,"via_invite":null}]}
        """.trimIndent()
        val parsed = EnvelopeParser.parseMembersList(memberWithNulls) as ControlResult.Ok
        assertEquals(1, parsed.data.size)
        assertNull(parsed.data[0].enrolledAt)
        assertNull(parsed.data[0].lastSeen)
        assertNull(parsed.data[0].viaInvite)
    }

    @Test
    fun jniControlApiZeroesPrivateKeyCopyAfterNativeCall() = runBlocking {
        val capturedCopies = mutableListOf<ByteArray>()
        val okId = readGolden("ok_identity.json")
        val okEnroll = readGolden("ok_enroll_connecting.json")

        val fakeNative = object : NativeControlBindings {
            override fun generateKeypair(): ByteArray = ByteArray(32) { 7 }
            override fun deriveIdentity(privateKeyBytes: ByteArray): String {
                capturedCopies.add(privateKeyBytes)
                return okId
            }

            override fun unlockSession(
                lanAddr: String?,
                p2pTicket: String?,
                masterKeyHex: String,
                relayUrl: String?,
                privateKeyBytes: ByteArray,
            ): String {
                capturedCopies.add(privateKeyBytes)
                return okId
            }

            override fun clearSession(): Boolean = true
            override fun resetConnection(): String = readGolden("ok_reset_connection.json")
            override fun updateTarget(lanAddr: String?, p2pTicket: String?, relayUrl: String?): String =
                readGolden("ok_update_target.json")

            override fun clusterStatus(): String = readGolden("ok_cluster_status.json")
            override fun listWorkers(): String = readGolden("ok_workers_list.json")
            override fun cancelTask(taskId: String): String = readGolden("ok_cancel_task.json")
            override fun createInvite(
                rolesCsv: String,
                maxUses: Int,
                expiresInSecs: Long,
                requireApproval: Boolean,
            ): String = readGolden("ok_created_invite.json")

            override fun listInvites(): String = readGolden("ok_invites_list.json")
            override fun revokeInvite(inviteId: String): String = readGolden("ok_invite_revoked.json")
            override fun listPendingEnrollments(): String = readGolden("ok_pending_enrollments.json")
            override fun approveEnrollment(
                pendingId: String,
                pairingCode: String,
                masterFingerprint: String?,
            ): String = readGolden("ok_approved_member.json")

            override fun rejectEnrollment(pendingId: String): String = readGolden("ok_rejected_enrollment.json")
            override fun listMembers(): String = readGolden("ok_members_list.json")
            override fun revokeMember(target: String): String = readGolden("ok_member_revoked.json")
            override fun renameMember(target: String, newName: String): String = readGolden("ok_member_renamed.json")
            override fun releaseWorkerId(workerId: String): String = readGolden("ok_worker_id_released.json")
            override fun parseInvite(inviteToken: String): String = readGolden("ok_parsed_invite.json")
            override fun startEnroll(
                inviteToken: String,
                privateKeyBytes: ByteArray,
                deviceName: String,
                os: String?,
                arch: String?,
                relayUrl: String?,
            ): String {
                capturedCopies.add(privateKeyBytes)
                return okEnroll
            }

            override fun pollEnroll(): String = readGolden("ok_enroll_idle.json")
            override fun cancelEnroll(): String = readGolden("ok_enroll_cancelled.json")
        }

        val api = JniControlApi(fakeNative, Dispatchers.Unconfined)
        val original = ByteArray(32) { (it + 10).toByte() }
        val expectedOriginal = original.copyOf()

        assertTrue(api.deriveIdentity(original) is ControlResult.Ok)
        assertTrue(api.unlockSession("192.0.2.10:8088", null, "22".repeat(32), null, original) is ControlResult.Ok)
        assertTrue(api.startEnroll("oxs1-invite:SAMPLE", original, "phone") is ControlResult.Ok)

        assertEquals(3, capturedCopies.size)
        val zeroes = ByteArray(32)
        for (copy in capturedCopies) {
            assertArrayEquals("Temporary JNI key buffer must be zeroed in finally", zeroes, copy)
        }
        assertArrayEquals("Caller's input array must not be mutated by JniControlApi", expectedOriginal, original)
    }
}
