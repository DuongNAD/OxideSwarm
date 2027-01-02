package com.oxideswarm.control.session

import com.oxideswarm.control.api.ApprovedMember
import com.oxideswarm.control.api.CancelTaskOutcome
import com.oxideswarm.control.api.ClusterProfile
import com.oxideswarm.control.api.ConnectionVia
import com.oxideswarm.control.api.ControlCallMeta
import com.oxideswarm.control.api.ControlErrorKind
import com.oxideswarm.control.api.ControlResult
import com.oxideswarm.control.api.EnrollState
import com.oxideswarm.control.api.FakeControlApi
import com.oxideswarm.control.api.HandoverUpdate
import com.oxideswarm.control.api.ParsedInvite
import com.oxideswarm.control.api.PendingEnrollment
import com.oxideswarm.control.api.UnlockedKeyMaterial
import com.oxideswarm.control.api.WorkerSummary
import com.oxideswarm.control.keys.ClusterStore
import com.oxideswarm.control.keys.KeyVault
import com.oxideswarm.control.keys.VaultCipherProvider
import com.oxideswarm.control.keys.VaultException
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
import java.io.File
import java.security.SecureRandom
import java.util.concurrent.CopyOnWriteArrayList
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Deterministic JVM unit tests for [ControlSession] covering every session, timeout, handover,
 * unwritable-disk resilience, owner confirmation, backoff, concurrency, network-change, and
 * pairing invariant from design 0130a §3–§6.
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

    private class TestVaultCipherProvider : VaultCipherProvider {
        private val rng = SecureRandom()
        private var key: SecretKey? = null

        private fun getOrCreateKey(): SecretKey {
            val existing = key
            if (existing != null) return existing
            val gen = KeyGenerator.getInstance("AES").apply { init(256, rng) }
            return gen.generateKey().also { key = it }
        }

        override fun createEncryptCipher(): Cipher {
            val iv = ByteArray(KeyVault.IV_LEN).also(rng::nextBytes)
            return Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(Cipher.ENCRYPT_MODE, getOrCreateKey(), GCMParameterSpec(128, iv))
            }
        }

        override fun createDecryptCipher(iv: ByteArray): Cipher {
            val k = key ?: throw VaultException.KeyInvalidated("missing key")
            return Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(Cipher.DECRYPT_MODE, k, GCMParameterSpec(128, iv))
            }
        }

        override fun deleteKey() {
            key = null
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

    private fun sampleKeyMaterial(masterHex: String = "22".repeat(32)): UnlockedKeyMaterial =
        UnlockedKeyMaterial(
            privateKey = ByteArray(32) { (it + 1).toByte() },
            pinnedMasterKeyHex = masterHex,
        )

    private fun samplePending(
        pendingId: String = "p1",
        roles: List<String> = listOf("worker"),
    ): PendingEnrollment = PendingEnrollment(
        pendingId = pendingId,
        memberId = "fedcba9876543210",
        publicKeyHex = "aa".repeat(32),
        fingerprint = "aaaa-bbbb-cccc-dddd",
        name = "laptop",
        os = "linux",
        arch = "x86_64",
        roles = roles,
        inviteId = "inv-1",
        masterFingerprint = "2222-2222-2222-2222",
        remoteAddr = "192.0.2.40:55555",
        requestedAt = 1_767_225_600L,
        expiresAt = 1_767_229_200L,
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
    fun mutationLockedWhileInFlightWarnsItMayHaveBeenCarriedOut() = runBlocking {
        val store = ClusterStore(tempFolder.newFolder("mutation-locked-inflight"))
        seedCluster(store)
        val api = FakeControlApi()
        val entered = CompletableDeferred<Unit>()
        val release = CompletableDeferred<Unit>()
        api.cancelTaskHandler = { taskId ->
            entered.complete(Unit)
            release.await()
            ControlResult.Ok(CancelTaskOutcome(taskId, true), api.defaultMeta)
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

            var result: ControlResult<CancelTaskOutcome>? = null
            val job = scope.launch {
                result = session.cancelTask("task-99")
            }
            withTimeout(2_000L) { entered.await() }

            // Lock AFTER the request was already dispatched to the master.
            session.lockNow(LockReason.SCREEN_OFF)
            release.complete(Unit)
            withTimeout(2_000L) { job.join() }

            val err = result as ControlResult.Err
            assertEquals(ControlErrorKind.NOT_UNLOCKED, err.kind)
            assertTrue(err.message.contains("may have been carried out"))
            assertTrue(err.message.contains("look at the list"))
        } finally {
            release.complete(Unit)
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
    fun handoverWithUnwritableFolderKeepsSessionOpenWithNewAddressAndShowsError() = runBlocking {
        val dir = tempFolder.newFolder("handover-readonly")
        val store = ClusterStore(dir)
        seedCluster(store)
        val api = FakeControlApi()
        val readyToPoll = CompletableDeferred<Unit>()
        val firstPollDone = CompletableDeferred<Unit>()
        val secondPollDone = CompletableDeferred<Unit>()
        val allowSecondPoll = CompletableDeferred<Unit>()
        val holdAfterSecondPoll = CompletableDeferred<Unit>()
        var pollNum = 0
        api.clusterStatusHandler = {
            pollNum += 1
            if (pollNum == 1) {
                readyToPoll.await()
                ControlResult.Ok(
                    data = api.sampleStatus,
                    meta = ControlCallMeta(
                        via = ConnectionVia.LAN,
                        connectedAddr = "192.0.2.77:8088",
                        handover = HandoverUpdate(
                            oldMasterAddr = "192.0.2.10:8088",
                            newMasterAddr = "192.0.2.77:8088",
                            epoch = 5L,
                            allAddrs = listOf("192.0.2.77:8088"),
                        ),
                    ),
                )
            } else {
                secondPollDone.complete(Unit)
                ControlResult.Ok(api.sampleStatus, api.defaultMeta)
            }
        }
        val clock = FakeControlClock()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)
        var madeReadOnly = false
        try {
            val session = ControlSession(
                api = api,
                clusterStore = store,
                clock = clock,
                scope = scope,
                delayFn = {
                    if (!firstPollDone.isCompleted) {
                        firstPollDone.complete(Unit)
                        allowSecondPoll.await()
                    } else {
                        holdAfterSecondPoll.await()
                    }
                },
                autoStartPolling = true,
            )
            session.initialize()
            assertTrue(session.unlock(sampleKeyMaterial()) is ControlResult.Ok)

            // Make the storage directory unwritable before the handover write happens, or if the
            // process has root privileges that ignore chmod, replace cluster.json with a non-empty
            // directory so atomic rename always fails cleanly.
            madeReadOnly = dir.setWritable(false)
            if (!madeReadOnly || dir.canWrite()) {
                val clusterFile = File(dir, ClusterStore.CLUSTER_FILE)
                clusterFile.delete()
                clusterFile.mkdir()
                File(clusterFile, "blocker").writeText("busy")
            }
            readyToPoll.complete(Unit)

            withTimeout(2_000L) { firstPollDone.await() }

            // Session MUST stay Open with the new address in memory and surface the save error.
            val open = session.state.value as? SessionState.Open
            assertNotNull("Session must stay Open on handover disk write failure", open)
            assertEquals("192.0.2.77:8088", open!!.profile.lanAddr)
            assertEquals("192.0.2.77:8088", api.lastTargetLanAddr)
            assertNotNull("Storage error must be surfaced to UI", open.lastError)
            assertEquals(ControlErrorKind.INTERNAL, open.lastError!!.kind)
            assertTrue(open.lastError!!.userHeadline.contains("could not be saved"))

            // Polling loop MUST still be alive and execute the next poll cleanly.
            allowSecondPoll.complete(Unit)
            withTimeout(2_000L) { secondPollDone.await() }
            assertTrue(session.state.value is SessionState.Open)
        } finally {
            readyToPoll.complete(Unit)
            allowSecondPoll.complete(Unit)
            holdAfterSecondPoll.complete(Unit)
            if (madeReadOnly) {
                dir.setWritable(true)
            }
            val clusterFile = File(dir, ClusterStore.CLUSTER_FILE)
            if (clusterFile.isDirectory) {
                clusterFile.deleteRecursively()
            }
            scope.cancel()
        }
    }

    @Test
    fun irreversibleActionsRequireFreshSingleUseOwnerConfirmation() = runBlocking {
        val dir = tempFolder.newFolder("owner-confirm")
        val store = ClusterStore(dir)
        seedCluster(store)
        val vault = KeyVault(dir, TestVaultCipherProvider())
        val masterHex = "22".repeat(32)
        vault.saveWithCipher(vault.prepareEncryptCipher(), ByteArray(32) { 1 }, masterHex)

        val otherDir = tempFolder.newFolder("other-cluster")
        val otherVault = KeyVault(otherDir, TestVaultCipherProvider())
        otherVault.saveWithCipher(otherVault.prepareEncryptCipher(), ByteArray(32) { 8 }, "99".repeat(32))

        val api = FakeControlApi()
        val clock = FakeControlClock(elapsedMs = 50_000L)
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
            assertTrue(session.unlock(sampleKeyMaterial(masterHex)) is ControlResult.Ok)

            val adminPending = samplePending(pendingId = "p-admin", roles = listOf("admin", "client"))
            assertTrue(adminPending.grantsAdmin)

            // 1. approveEnrollment MUST refuse admin enrollments without OwnerConfirmation.
            val unconfirmedAdmin = session.approveEnrollment(adminPending, "123456")
            assertTrue(unconfirmedAdmin is ControlResult.Err)
            assertEquals(ControlErrorKind.INVALID_INPUT, (unconfirmedAdmin as ControlResult.Err).kind)
            assertFalse(api.calls.contains("approveEnrollment:p-admin"))

            // 2. approveAdminEnrollment with a real KeyVault OwnerConfirmation succeeds.
            val conf1 = vault.confirmOwner(vault.prepareDecryptCipher(), clock)
            val approved = session.approveAdminEnrollment(adminPending, "123 456", conf1)
            assertTrue(approved is ControlResult.Ok)
            assertTrue(api.calls.contains("approveEnrollment:p-admin"))
            assertTrue(conf1.isUsed())

            // 3. Reusing the same OwnerConfirmation for revokeMember is refused (single-use).
            val reusedRevoke = session.revokeMember("victim-1", conf1)
            assertTrue(reusedRevoke is ControlResult.Err)
            assertEquals(ControlErrorKind.INVALID_INPUT, (reusedRevoke as ControlResult.Err).kind)
            assertFalse(api.calls.contains("revokeMember:victim-1"))

            // 4. Expired OwnerConfirmation (> 60s) is refused.
            val confExpired = vault.confirmOwner(vault.prepareDecryptCipher(), clock)
            clock.advance(60_001L)
            val expiredRevoke = session.revokeMember("victim-1", confExpired)
            assertTrue(expiredRevoke is ControlResult.Err)
            assertEquals(ControlErrorKind.INVALID_INPUT, (expiredRevoke as ControlResult.Err).kind)
            assertFalse(api.calls.contains("revokeMember:victim-1"))

            // 5. Confirmation from a different cluster's owner_key.bin is refused.
            val wrongClusterConf = otherVault.confirmOwner(otherVault.prepareDecryptCipher(), clock)
            val wrongClusterRevoke = session.revokeMember("victim-1", wrongClusterConf)
            assertTrue(wrongClusterRevoke is ControlResult.Err)
            assertEquals(ControlErrorKind.INVALID_INPUT, (wrongClusterRevoke as ControlResult.Err).kind)
            assertFalse(api.calls.contains("revokeMember:victim-1"))

            // 6. Fresh valid OwnerConfirmation succeeds for revokeMember.
            val confFresh = vault.confirmOwner(vault.prepareDecryptCipher(), clock)
            val revoked = session.revokeMember("victim-1", confFresh)
            assertTrue(revoked is ControlResult.Ok)
            assertTrue(api.calls.contains("revokeMember:victim-1"))
            assertTrue(confFresh.isUsed())

            // 7. createInvite MUST refuse any invite granting the admin role (design 0130a §5).
            for (badRoles in listOf("admin", "ADMIN", "worker, admin", "client,Admin")) {
                val adminInv = session.createInvite(rolesCsv = badRoles, expiresInSecs = 900L)
                assertTrue("Expected Err for rolesCsv='$badRoles'", adminInv is ControlResult.Err)
                assertEquals(ControlErrorKind.INVALID_INPUT, (adminInv as ControlResult.Err).kind)
                assertFalse(api.calls.contains("createInvite:$badRoles"))
            }
            val workerInv = session.createInvite(rolesCsv = "worker", expiresInSecs = 900L)
            assertTrue(workerInv is ControlResult.Ok)
            assertTrue(api.calls.contains("createInvite:worker"))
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

            val workerPending = samplePending(pendingId = "p1", roles = listOf("worker"))

            // Reject invalid 6-digit code locally before touching the API.
            val badCode = session.approveEnrollment(workerPending, "12345")
            assertTrue(badCode is ControlResult.Err)
            assertEquals(ControlErrorKind.INVALID_INPUT, (badCode as ControlResult.Err).kind)

            var approvedCode: String? = null
            api.approveHandler = { pendingId, code, _ ->
                approvedCode = code
                ControlResult.Ok(
                    ApprovedMember(pendingId, "m2", "laptop", listOf("worker")),
                    api.defaultMeta,
                )
            }

            val poll1 = scope.launch { session.pollOnce() }
            withTimeout(2_000L) { entered.await() }

            // Launch a second poll AND a mutation while poll1 is active.
            val poll2 = scope.launch { session.pollOnce() }
            val mutation = scope.launch {
                val res = session.approveEnrollment(workerPending, "123 456")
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
        assertEquals(1_767_225_600_000L, offline.lastConnectedWallMs!!)
        assertEquals("timeout", offline.userDetail)
        assertFalse(
            "Raw epoch milliseconds must not be baked into user-facing text",
            offline.userDetail!!.contains("1767225600000"),
        )

        val refused = ControlSession.formatError(ControlErrorKind.REFUSED, "only admin members", null)
        assertEquals("only admin members", refused.userHeadline)

        val internal = ControlSession.formatError(ControlErrorKind.INTERNAL, "boom", null)
        assertEquals("Something went wrong in the app", internal.userHeadline)
    }
}
