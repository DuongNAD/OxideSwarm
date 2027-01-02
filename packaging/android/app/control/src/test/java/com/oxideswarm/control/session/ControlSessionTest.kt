package com.oxideswarm.control.session

import com.oxideswarm.control.api.ClusterProfile
import com.oxideswarm.control.api.ConnectionVia
import com.oxideswarm.control.api.ControlCallMeta
import com.oxideswarm.control.api.ControlErrorKind
import com.oxideswarm.control.api.ControlResult
import com.oxideswarm.control.api.EnrollState
import com.oxideswarm.control.api.FakeControlApi
import com.oxideswarm.control.api.HandoverUpdate
import com.oxideswarm.control.api.ParsedInvite
import com.oxideswarm.control.api.UnlockedKeyMaterial
import com.oxideswarm.control.api.WorkerSummary
import com.oxideswarm.control.keys.ClusterStore
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.util.concurrent.CopyOnWriteArrayList

/**
 * Deterministic JVM unit tests for [ControlSession] covering every session, timeout, handover,
 * backoff, concurrency, network-change, and pairing invariant from design 0130a §3–§6.
 */
class ControlSessionTest {
    @get:Rule
    val tempFolder = TemporaryFolder()

    private class FakeControlClock(
        var elapsedMs: Long = 10_000L,
        var wallMs: Long = 1_767_225_600_000L,
    ) : ControlClock {
        override fun elapsedRealtimeMs(): Long = elapsedMs
        override fun wallClockMs(): Long = wallMs

        fun advance(ms: Long) {
            elapsedMs += ms
            wallMs += ms
        }
    }

    private fun seedCluster(store: ClusterStore): ClusterProfile {
        val profile = ClusterProfile(
            name = "Lab Cluster",
            lanAddr = "192.0.2.10:8088",
            p2pTicket = "iroh://ticket-initial",
            memberId = "0123456789abcdef",
            pairedAtEpochSec = 1_767_225_600L,
        )
        store.save(profile)
        return profile
    }

    private fun sampleKeyMaterial(): UnlockedKeyMaterial =
        UnlockedKeyMaterial(
            privateKey = ByteArray(32) { (it + 1).toByte() },
            pinnedMasterKeyHex = "22".repeat(32),
        )

    @Test
    fun backgroundTimeout_4m59sStaysOpen_5m01sLocksAndWipes() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("bg-timeout"))
        seedCluster(store)
        val api = FakeControlApi()
        val clock = FakeControlClock()
        val bgTimerHold = CompletableDeferred<Unit>()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Unconfined)
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                delayFn = { bgTimerHold.await() },
                autoStartPolling = false,
            )
            assertTrue(session.initialize() is SessionState.Locked)
            assertTrue(session.unlock(sampleKeyMaterial()) is ControlResult.Ok)
            assertTrue(session.pollOnce())
            assertTrue(session.state.value is SessionState.Open)

            // 4 min 59 sec in background -> still open when returning to foreground.
            session.onBackgrounded()
            clock.advance(299_000L)
            assertTrue(session.onForegrounded())
            assertTrue(session.state.value is SessionState.Open)
            assertEquals(0, api.clearSessionCount.get())

            // 5 min 01 sec in background (even if background timer was frozen by Android) -> locked.
            session.onBackgrounded()
            clock.advance(301_000L)
            assertFalse(session.onForegrounded())
            val locked = session.state.value as SessionState.Locked
            assertEquals(LockReason.BACKGROUND_TIMEOUT, locked.reason)
            assertEquals(1, api.clearSessionCount.get())
            assertFalse(api.unlocked)
        } finally {
            bgTimerHold.complete(Unit)
            scope.cancel()
        }
    }

    @Test
    fun backgroundTimerFiresWhileBackgrounded() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("bg-timer"))
        seedCluster(store)
        val api = FakeControlApi()
        val clock = FakeControlClock()
        val releaseTimer = CompletableDeferred<Unit>()
        val timerArmed = CompletableDeferred<Long>()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                delayFn = { ms ->
                    timerArmed.complete(ms)
                    releaseTimer.await()
                },
                autoStartPolling = false,
            )
            session.initialize()
            assertTrue(session.unlock(sampleKeyMaterial()) is ControlResult.Ok)

            session.onBackgrounded()
            assertEquals(ControlSession.BACKGROUND_LOCK_TIMEOUT_MS, withTimeout(2_000L) { timerArmed.await() })
            assertTrue(session.state.value is SessionState.Open)

            releaseTimer.complete(Unit)
            withTimeout(2_000L) {
                while (session.state.value !is SessionState.Locked) {
                    kotlinx.coroutines.delay(5)
                }
            }
            val locked = session.state.value as SessionState.Locked
            assertEquals(LockReason.BACKGROUND_TIMEOUT, locked.reason)
            assertEquals(1, api.clearSessionCount.get())
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun screenOffWipesImmediatelyAndClearsData() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("screen-off"))
        seedCluster(store)
        val api = FakeControlApi()
        val clock = FakeControlClock()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Unconfined)
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                autoStartPolling = false,
            )
            session.initialize()
            val km = sampleKeyMaterial()
            assertTrue(session.unlock(km) is ControlResult.Ok)
            // Unlock must wipe caller key material in finally.
            assertArrayEquals(ByteArray(32), km.privateKey)
            assertEquals("22".repeat(32), api.lastUnlockedMasterKeyHex)

            assertTrue(session.pollOnce())
            assertNotNull((session.state.value as SessionState.Open).data)

            session.onScreenOff()
            val locked = session.state.value as SessionState.Locked
            assertEquals(LockReason.SCREEN_OFF, locked.reason)
            assertEquals(1, api.clearSessionCount.get())
            assertFalse(api.unlocked)
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun wipeDuringInFlightRequestDiscardsStaleResultAndHandover() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("wipe-inflight"))
        seedCluster(store)
        val api = FakeControlApi()
        val entered = CompletableDeferred<Unit>()
        val release = CompletableDeferred<Unit>()
        api.onEnterClusterStatus = entered
        api.releaseClusterStatus = release
        api.clusterStatusHandler = {
            ControlResult.Ok(
                data = api.sampleStatus,
                meta = ControlCallMeta(
                    via = ConnectionVia.LAN,
                    connectedAddr = "192.0.2.10:8088",
                    handover = HandoverUpdate(
                        oldMasterAddr = "192.0.2.10:8088",
                        newMasterAddr = "192.0.2.99:8088",
                        epoch = 9L,
                        allAddrs = listOf("192.0.2.99:8088"),
                    ),
                ),
            )
        }
        val clock = FakeControlClock()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                autoStartPolling = false,
            )
            session.initialize()
            assertTrue(session.unlock(sampleKeyMaterial()) is ControlResult.Ok)

            val pollJob = scope.launch { session.pollOnce() }
            withTimeout(2_000L) { entered.await() }
            assertEquals(1, api.activeClusterStatusCalls.get())

            // Wipe while request is in flight: clearSession() runs at once without blocking.
            session.lockNow(LockReason.SCREEN_OFF)
            assertEquals(1, api.clearSessionCount.get())
            assertTrue(session.state.value is SessionState.Locked)

            withTimeout(2_000L) { pollJob.join() }

            val st = session.state.value as SessionState.Locked
            assertEquals(LockReason.SCREEN_OFF, st.reason)
            assertEquals("192.0.2.10:8088", store.load()!!.lanAddr)
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun handoverInOkAndErrBothPersistClusterJsonAndUpdateTarget() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("handover"))
        seedCluster(store)
        val api = FakeControlApi()
        val clock = FakeControlClock()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Unconfined)
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                autoStartPolling = false,
            )
            session.initialize()
            assertTrue(session.unlock(sampleKeyMaterial()) is ControlResult.Ok)

            // 1. Handover inside Ok.meta.handover
            api.clusterStatusHandler = {
                ControlResult.Ok(
                    data = api.sampleStatus,
                    meta = ControlCallMeta(
                        via = ConnectionVia.P2P,
                        connectedAddr = "iroh://ticket-2",
                        handover = HandoverUpdate(
                            oldMasterAddr = "192.0.2.10:8088",
                            newMasterAddr = "192.0.2.20:8088",
                            epoch = 2L,
                            allAddrs = listOf("192.0.2.20:8088", "iroh://ticket-2"),
                        ),
                    ),
                )
            }
            assertTrue(session.pollOnce())
            assertEquals("192.0.2.20:8088", store.load()!!.lanAddr)
            assertEquals("iroh://ticket-2", store.load()!!.p2pTicket)
            assertEquals("192.0.2.20:8088", api.lastTargetLanAddr)
            assertEquals("iroh://ticket-2", api.lastTargetP2pTicket)
            assertEquals("192.0.2.20:8088", (session.state.value as SessionState.Open).profile.lanAddr)

            // 2. Handover inside Err.handover (e.g., REFUSED on new master)
            api.clusterStatusHandler = {
                ControlResult.Err(
                    kind = ControlErrorKind.REFUSED,
                    message = "only admin members can read status",
                    handover = HandoverUpdate(
                        oldMasterAddr = "192.0.2.20:8088",
                        newMasterAddr = "192.0.2.30:8088",
                        epoch = 3L,
                        allAddrs = listOf("192.0.2.30:8088"),
                    ),
                )
            }
            assertFalse(session.pollOnce())
            assertEquals("192.0.2.30:8088", store.load()!!.lanAddr)
            assertEquals("iroh://ticket-2", store.load()!!.p2pTicket)
            assertEquals("192.0.2.30:8088", api.lastTargetLanAddr)
            val openAfterErr = session.state.value as SessionState.Open
            assertEquals("192.0.2.30:8088", openAfterErr.profile.lanAddr)
            assertEquals(ControlErrorKind.REFUSED, openAfterErr.lastError?.kind)
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun errorBackoffFollows5_10_20_30_andRefreshNowWakesEarly() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("backoff"))
        seedCluster(store)
        val api = FakeControlApi()
        var attempt = 0
        val recovered = CompletableDeferred<Unit>()
        api.clusterStatusHandler = {
            attempt += 1
            if (attempt <= 5) {
                ControlResult.Err(ControlErrorKind.CONNECTION_FAILED, "unreachable #$attempt")
            } else {
                recovered.complete(Unit)
                ControlResult.Ok(api.sampleStatus, api.defaultMeta)
            }
        }
        val recordedDelays = CopyOnWriteArrayList<Long>()
        val waitingOnFifthBackoff = CompletableDeferred<Unit>()
        val holdFifthBackoff = CompletableDeferred<Unit>()
        val holdAfterRecovery = CompletableDeferred<Unit>()
        val clock = FakeControlClock()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                delayFn = { ms ->
                    recordedDelays.add(ms)
                    when (recordedDelays.size) {
                        5 -> {
                            waitingOnFifthBackoff.complete(Unit)
                            holdFifthBackoff.await()
                        }
                        6 -> holdAfterRecovery.await()
                        else -> Unit
                    }
                },
                autoStartPolling = true,
            )
            session.initialize()
            assertTrue(session.unlock(sampleKeyMaterial()) is ControlResult.Ok)

            withTimeout(2_000L) { waitingOnFifthBackoff.await() }
            assertEquals(
                listOf(5_000L, 10_000L, 20_000L, 30_000L, 30_000L),
                recordedDelays.toList(),
            )

            // "Try now" wakes early without releasing holdFifthBackoff.
            session.refreshNow()
            withTimeout(2_000L) { recovered.await() }

            // Wait until the loop records the post-recovery 5s normal poll delay.
            withTimeout(2_000L) {
                while (recordedDelays.size < 6) {
                    kotlinx.coroutines.delay(5)
                }
            }
            assertEquals(5_000L, recordedDelays[5].toLong())
            assertNull((session.state.value as SessionState.Open).lastError)
        } finally {
            holdFifthBackoff.complete(Unit)
            holdAfterRecovery.complete(Unit)
            scope.cancel()
        }
    }

    @Test
    fun noOverlappingPollsAndMutationSerializesThenRefreshes() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("mutex"))
        seedCluster(store)
        val api = FakeControlApi()
        val entered = CompletableDeferred<Unit>()
        val release = CompletableDeferred<Unit>()
        api.onEnterClusterStatus = entered
        api.releaseClusterStatus = release

        val clock = FakeControlClock()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                autoStartPolling = false,
            )
            session.initialize()
            assertTrue(session.unlock(sampleKeyMaterial()) is ControlResult.Ok)

            // Reject invalid 6-digit code locally before touching the API.
            val badCode = session.approveEnrollment("p1", "12345")
            assertTrue(badCode is ControlResult.Err)
            assertEquals(ControlErrorKind.INVALID_INPUT, (badCode as ControlResult.Err).kind)

            var approvedCode: String? = null
            api.approveHandler = { pendingId, code, _ ->
                approvedCode = code
                ControlResult.Ok(
                    com.oxideswarm.control.api.ApprovedMember(pendingId, "m2", "laptop", listOf("worker")),
                    api.defaultMeta,
                )
            }

            val poll1 = scope.launch { session.pollOnce() }
            withTimeout(2_000L) { entered.await() }

            // Launch a second poll AND a mutation while poll1 is active.
            val poll2 = scope.launch { session.pollOnce() }
            val mutation = scope.launch {
                val res = session.approveEnrollment("p1", "123 456")
                assertTrue(res is ControlResult.Ok)
            }

            // Clear barrier for subsequent polls and release poll1.
            api.onEnterClusterStatus = null
            api.releaseClusterStatus = null
            release.complete(Unit)

            withTimeout(2_000L) {
                poll1.join()
                poll2.join()
                mutation.join()
            }

            assertEquals(1, api.maxConcurrentClusterStatusCalls.get())
            assertEquals("123456", approvedCode)

            val approveIdx = api.calls.indexOf("approveEnrollment:p1")
            assertTrue("approveEnrollment must be called", approveIdx >= 0)
            val statusAfterApprove = api.calls.subList(approveIdx + 1, api.calls.size).contains("clusterStatus")
            assertTrue("Mutation must trigger an immediate refresh", statusAfterApprove)
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun networkChangeResetsConnectionAndWakesPollLoop() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("net-change"))
        seedCluster(store)
        val api = FakeControlApi()
        val firstPollDone = CompletableDeferred<Unit>()
        val secondPollDone = CompletableDeferred<Unit>()
        var statusCalls = 0
        api.clusterStatusHandler = {
            statusCalls += 1
            if (statusCalls == 1) firstPollDone.complete(Unit)
            if (statusCalls >= 2) secondPollDone.complete(Unit)
            ControlResult.Ok(api.sampleStatus, api.defaultMeta)
        }
        val holdWait = CompletableDeferred<Unit>()
        val clock = FakeControlClock()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                delayFn = { holdWait.await() },
                autoStartPolling = true,
            )
            session.initialize()
            assertTrue(session.unlock(sampleKeyMaterial()) is ControlResult.Ok)
            withTimeout(2_000L) { firstPollDone.await() }

            session.onNetworkChanged()
            withTimeout(2_000L) { secondPollDone.await() }
            assertEquals(1, api.resetConnectionCount.get())
        } finally {
            holdWait.complete(Unit)
            scope.cancel()
        }
    }

    @Test
    fun goneWorkersNoticeShownForTenSecondsThenCleared() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("gone-workers"))
        seedCluster(store)
        val api = FakeControlApi()
        val w1 = WorkerSummary("desktop-1", 8, 16384, false, false)
        val w2 = WorkerSummary("gpu-2", 16, 32768, true, false)
        val clock = FakeControlClock()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Unconfined)
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                autoStartPolling = false,
            )
            session.initialize()
            assertTrue(session.unlock(sampleKeyMaterial()) is ControlResult.Ok)

            api.sampleStatus = api.sampleStatus.copy(workers = listOf(w1, w2))
            assertTrue(session.pollOnce())
            assertTrue((session.state.value as SessionState.Open).goneWorkers.isEmpty())

            // gpu-2 disappears at t + 5s.
            clock.advance(5_000L)
            api.sampleStatus = api.sampleStatus.copy(workers = listOf(w1))
            assertTrue(session.pollOnce())
            assertEquals(listOf("gpu-2"), (session.state.value as SessionState.Open).goneWorkers.map { it.workerName })

            // Still shown at +7s after notice.
            clock.advance(7_000L)
            assertTrue(session.pollOnce())
            assertEquals(listOf("gpu-2"), (session.state.value as SessionState.Open).goneWorkers.map { it.workerName })

            // Expired after >= 10s since noticed.
            clock.advance(4_000L)
            assertTrue(session.pollOnce())
            assertTrue((session.state.value as SessionState.Open).goneWorkers.isEmpty())
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun pairingSavesKeyBeforeStartEnrollHandlesResumeExpiredRefusedNonAdminAndCancelRace() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("pairing"))
        val api = FakeControlApi()
        val clock = FakeControlClock()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Unconfined)
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                autoStartPolling = false,
            )
            assertTrue(session.initialize() is SessionState.NoCluster)

            val validInvite = ParsedInvite(
                master = "192.0.2.10:8088",
                hasTicket = true,
                masterKeyHex = "22".repeat(32),
                masterFingerprint = "aaaa-bbbb-cccc-dddd",
                inviteId = "0102030405060708",
                expiresAt = 1_767_229_200L,
                expired = false,
                roles = listOf("admin"),
                requireApproval = true,
            )
            assertTrue(validInvite.grantsAdmin)

            // 1. Expired invite refused before generating or saving any key.
            var savedAny = false
            val expiredRes = session.startPairing(
                parsedInvite = validInvite.copy(expired = true),
                rawInviteToken = "oxs1-invite:EXPIRED",
                deviceName = "My Phone",
                saveEncryptedKey = { _, _ -> savedAny = true },
            )
            assertTrue(expiredRes is ControlResult.Err)
            assertEquals(ControlErrorKind.INVALID_INPUT, (expiredRes as ControlResult.Err).kind)
            assertFalse(savedAny)

            // 2. Non-admin invite clearly flags grantsAdmin == false.
            val nonAdminInvite = validInvite.copy(roles = listOf("worker"))
            assertFalse(nonAdminInvite.grantsAdmin)

            // 3. Normal pairing persists encrypted key BEFORE calling startEnroll.
            val timeline = mutableListOf<String>()
            var savedPriv: ByteArray? = null
            var savedMasterHex: String? = null
            api.startEnrollHandler = { _, keyBytes, _, _, _, _ ->
                timeline.add("startEnroll")
                assertArrayEquals(savedPriv, keyBytes)
                ControlResult.Ok(
                    EnrollState.Pending(
                        pendingId = "p1",
                        pairingCode = "654321",
                        masterFingerprint = "aaaa-bbbb-cccc-dddd",
                        via = ConnectionVia.LAN,
                        connectedAddr = "192.0.2.10:8088",
                    ),
                )
            }
            val startRes = session.startPairing(
                parsedInvite = validInvite,
                rawInviteToken = "oxs1-invite:VALID",
                deviceName = "My Phone",
                saveEncryptedKey = { priv, master ->
                    timeline.add("saveEncryptedKey")
                    savedPriv = priv.copyOf()
                    savedMasterHex = master
                },
            )
            assertTrue(startRes is ControlResult.Ok)
            assertEquals(listOf("saveEncryptedKey", "startEnroll"), timeline)
            assertEquals("22".repeat(32), savedMasterHex)

            // 4. Crash-resume with existing key reuses saved key, never regenerates or overwrites.
            val existing = UnlockedKeyMaterial(savedPriv!!.copyOf(), "22".repeat(32))
            var resumedWithKey: ByteArray? = null
            api.startEnrollHandler = { _, keyBytes, _, _, _, _ ->
                resumedWithKey = keyBytes.copyOf()
                ControlResult.Ok(EnrollState.Failed(ControlErrorKind.REFUSED, "enrollment was rejected"))
            }
            val resumeRes = session.startPairing(
                parsedInvite = validInvite,
                rawInviteToken = "oxs1-invite:VALID",
                deviceName = "My Phone",
                saveEncryptedKey = { _, _ -> throw AssertionError("must not regenerate key on resume") },
                existingKeyMaterial = existing,
            )
            assertArrayEquals(savedPriv, resumedWithKey)
            assertArrayEquals("existing key material must be wiped after resume", ByteArray(32), existing.privateKey)
            val failed = (resumeRes as ControlResult.Ok).data as EnrollState.Failed
            assertEquals(ControlErrorKind.REFUSED, failed.errorKind)

            // 5. Cancel when approval had already arrived keeps key and writes cluster.json!
            var deletedKeyCount = 0
            api.cancelEnrollHandler = {
                ControlResult.Ok(
                    EnrollState.Enrolled(
                        memberId = "0123456789abcdef",
                        roles = listOf("admin"),
                        masterKeyHex = "22".repeat(32),
                        masterFingerprint = "aaaa-bbbb-cccc-dddd",
                        lanAddr = "192.0.2.10:8088",
                        p2pTicket = "iroh://ticket-enrolled",
                        via = ConnectionVia.LAN,
                    ),
                )
            }
            val cancelRaceRes = session.cancelPairing(
                clusterName = "Home Cluster",
                deleteEncryptedKey = { deletedKeyCount += 1 },
            )
            assertTrue((cancelRaceRes as ControlResult.Ok).data is EnrollState.Enrolled)
            assertEquals("Key must be kept when cancel returns Enrolled", 0, deletedKeyCount)
            assertNotNull("cluster.json must be written when cancel returns Enrolled", store.load())
            assertTrue(session.state.value is SessionState.Locked)

            // 6. Cancel when genuinely cancelled deletes the unused key.
            api.cancelEnrollHandler = { ControlResult.Ok(EnrollState.Cancelled) }
            val cancelNormalRes = session.cancelPairing(
                clusterName = "Home Cluster",
                deleteEncryptedKey = { deletedKeyCount += 1 },
            )
            assertEquals(EnrollState.Cancelled, (cancelNormalRes as ControlResult.Ok).data)
            assertEquals(1, deletedKeyCount)

            // 7. Remove cluster clears session, deletes key, deletes cluster.json -> NoCluster.
            session.removeCluster(deleteEncryptedKey = { deletedKeyCount += 1 })
            assertEquals(2, deletedKeyCount)
            assertNull(store.load())
            assertTrue(session.state.value is SessionState.NoCluster)
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun formatErrorMatchesDesign0130aGuidance() {
        val revoked = ControlSession.formatError(ControlErrorKind.AUTH_FAILED, "revoked", null)
        assertTrue(revoked.userHeadline.contains("does not accept this phone"))

        val ver = ControlSession.formatError(ControlErrorKind.INCOMPATIBLE_VERSION, "v12", null)
        assertEquals("Update the master or this app", ver.userHeadline)

        val offline = ControlSession.formatError(ControlErrorKind.CONNECTION_FAILED, "timeout", 1_767_225_600_000L)
        assertEquals("No connection", offline.userHeadline)
        assertTrue(offline.userDetail!!.contains("1767225600000"))

        val refused = ControlSession.formatError(ControlErrorKind.REFUSED, "only admin members", null)
        assertEquals("only admin members", refused.userHeadline)

        val internal = ControlSession.formatError(ControlErrorKind.INTERNAL, "boom", null)
        assertEquals("Something went wrong in the app", internal.userHeadline)
    }
}
