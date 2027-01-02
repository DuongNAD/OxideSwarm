package com.oxideswarm.control.ui

import com.oxideswarm.control.api.ClusterProfile
import com.oxideswarm.control.api.ConnectionVia
import com.oxideswarm.control.api.ControlErrorKind
import com.oxideswarm.control.api.ControlResult
import com.oxideswarm.control.api.EnrollState
import com.oxideswarm.control.api.FakeControlApi
import com.oxideswarm.control.api.MemberItem
import com.oxideswarm.control.api.ParsedInvite
import com.oxideswarm.control.api.PendingEnrollment
import com.oxideswarm.control.api.UnlockedKeyMaterial
import com.oxideswarm.control.api.WorkerSummary
import com.oxideswarm.control.keys.ClusterStore
import com.oxideswarm.control.keys.KeyVault
import com.oxideswarm.control.keys.VaultCipherProvider
import com.oxideswarm.control.session.ControlClock
import com.oxideswarm.control.session.ControlSession
import com.oxideswarm.control.session.SessionState
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.cancel
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.yield
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.security.SecureRandom
import java.util.TimeZone
import java.util.concurrent.atomic.AtomicInteger
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Pure-JVM tests for CT3-c and CT3-d UI formatting, 6-digit code input, pairing state machine,
 * and 4-tab presentation logic (design 0130a §5 & §6).
 */
class ControlUiAndPairingTest {
    @get:Rule
    val tempFolder = TemporaryFolder()

    private class FakeClock(
        var elapsedMs: Long = 10_000L,
        var wallMs: Long = 1_767_225_800_000L,
    ) : ControlClock {
        override fun elapsedRealtimeMs(): Long = elapsedMs
        override fun wallClockMs(): Long = wallMs
    }

    private class InMemoryCipherProvider : VaultCipherProvider {
        private var key: SecretKey? = null
        private val random = SecureRandom()

        private fun getOrCreateKey(): SecretKey {
            val existing = key
            if (existing != null) return existing
            val gen = KeyGenerator.getInstance("AES").apply { init(256) }
            return gen.generateKey().also { key = it }
        }

        override fun createEncryptCipher(): Cipher {
            val iv = ByteArray(12).also { random.nextBytes(it) }
            return Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(Cipher.ENCRYPT_MODE, getOrCreateKey(), GCMParameterSpec(128, iv))
            }
        }

        override fun createDecryptCipher(iv: ByteArray): Cipher =
            Cipher.getInstance("AES/GCM/NoPadding").apply {
                init(Cipher.DECRYPT_MODE, getOrCreateKey(), GCMParameterSpec(128, iv))
            }

        override fun deleteKey() {
            key = null
        }
    }

    // =========================================================================
    // 6-digit code parser & untrusted remote text sanitization (§5 & §6)
    // =========================================================================

    @Test
    fun parseSixDigitCodeAcceptsDigitsAndSpacesAndRejectsInvalidInput() {
        assertEquals("123456", ControlUiFormatter.parseSixDigitCode("123456"))
        assertEquals("123456", ControlUiFormatter.parseSixDigitCode("123 456"))
        assertEquals("123456", ControlUiFormatter.parseSixDigitCode("  12 34\t56 \n"))
        assertEquals("123456", ControlUiFormatter.parseSixDigitCode("123-456"))
        assertEquals("123 456", ControlUiFormatter.formatSixDigitCodeForDisplay("123456"))

        assertNull(ControlUiFormatter.parseSixDigitCode(""))
        assertNull(ControlUiFormatter.parseSixDigitCode("12345"))
        assertNull(ControlUiFormatter.parseSixDigitCode("1234567"))
        assertNull(ControlUiFormatter.parseSixDigitCode("12345a"))
        assertNull(ControlUiFormatter.parseSixDigitCode("123.456"))
    }

    @Test
    fun sanitizeDisplayTextStripsControlsAndBidiAndCapsAt64Chars() {
        val raw = "worker\u202E-\u2066name\n\t\u200Fwith   spaces"
        assertEquals("worker-name with spaces", ControlUiFormatter.sanitizeDisplayText(raw))

        val tooLong = "x".repeat(90)
        assertEquals(64, ControlUiFormatter.sanitizeDisplayText(tooLong).length)
    }

    @Test
    fun fingerprintMatchesSha256First16HexGrouped() {
        // SHA-256 of 32 zero bytes = 66687aadf862bd776c8fc18b8e9f8e20...
        assertEquals(
            "6668-7aad-f862-bd77",
            ControlUiFormatter.fingerprintFromPublicKeyHex("00".repeat(32)),
        )
    }

    @Test
    fun errorFormattingUsesHumanHeadlinesAndFormatsNumericLastConnectedTime() {
        val utc = TimeZone.getTimeZone("UTC")
        // 2026-01-01 00:00:05 UTC = 1_767_225_605_000 ms
        val connErr = ControlSession.formatError(
            ControlErrorKind.CONNECTION_FAILED,
            "tcp refused",
            1_767_225_605_000L,
        )
        val formattedConn = ControlUiFormatter.formatError(connErr, utc)
        assertEquals("No connection", formattedConn.headline)
        assertEquals("Last connected at 00:00:05", formattedConn.lastConnectedText)
        assertEquals("tcp refused", formattedConn.details)

        val authErr = ControlUiFormatter.formatError(
            ControlSession.formatError(ControlErrorKind.AUTH_FAILED, "revoked", null),
            utc,
        )
        assertEquals(
            "The master does not accept this phone any more. It may have been revoked.",
            authErr.headline,
        )

        val verErr = ControlUiFormatter.formatError(
            ControlSession.formatError(ControlErrorKind.INCOMPATIBLE_VERSION, "peer 11 vs 12", null),
            utc,
        )
        assertTrue(verErr.headline.contains("Update the master or this app"))
        assertTrue(verErr.headline.contains("peer 11 vs 12"))

        val internalErr = ControlUiFormatter.formatError(
            ControlSession.formatError(ControlErrorKind.INTERNAL, "io boom", null),
            utc,
        )
        assertEquals("Something went wrong in the app", internalErr.headline)
        assertEquals("io boom", internalErr.details)

        val lockedAfterSendErr = ControlUiFormatter.formatError(
            ControlSession.formatError(
                ControlErrorKind.NOT_UNLOCKED,
                ControlSession.LOCKED_AFTER_SEND_MESSAGE,
                null,
            ),
            utc,
        )
        assertEquals(ControlSession.LOCKED_AFTER_SEND_MESSAGE, lockedAfterSendErr.headline)

        val genericNotUnlockedErr = ControlUiFormatter.formatError(
            ControlSession.formatError(ControlErrorKind.NOT_UNLOCKED, "locked", null),
            utc,
        )
        assertEquals("Unlock to continue", genericNotUnlockedErr.headline)
    }

    @Test
    fun inviteOptionsNeverExposeAdminRoleAndMatchDesignDurations() {
        assertEquals(
            listOf("worker", "client"),
            ControlUiFormatter.InviteRoleOption.values().map { it.wireRole },
        )
        assertEquals(
            listOf(900L, 3600L, 86400L),
            ControlUiFormatter.InviteDurationOption.values().map { it.seconds },
        )
    }

    // =========================================================================
    // Pairing state machine tests (§5 & §6)
    // =========================================================================

    @Test
    fun pairingStopsOnExpiredInviteAndWarnsWhenWithoutAdminRole() = runBlocking {
        val dir = tempFolder.newFolder("pair-preview")
        val api = FakeControlApi()
        val scope = CoroutineScope(SupervisorJob())
        val session = ControlSession(api, ClusterStore(dir), FakeClock(), scope, autoStartPolling = false)
        val controller = PairingController(session)

        try {
            // 1. No screen lock blocks pairing until enabled.
            controller.setScreenLockAvailable(false)
            assertTrue(controller.state.value is PairingUiState.NeedsScreenLock)
            controller.setScreenLockAvailable(true)
            assertTrue(controller.state.value is PairingUiState.InviteEntry)

            // 2. Expired invite stops at preview and cannot continue.
            api.parseInviteHandler = {
                ControlResult.Ok(
                    ParsedInvite(
                        master = "192.0.2.10:8088",
                        masterKeyHex = "22".repeat(32),
                        masterFingerprint = "aaaa-bbbb-cccc-dddd",
                        inviteId = "inv-exp",
                        expiresAt = 1_700_000_000L,
                        expired = true,
                        roles = listOf("admin"),
                        requireApproval = true,
                    ),
                )
            }
            assertTrue(controller.checkInvite("oxs1-invite:expired", hasExistingKey = false))
            val expiredPreview = controller.state.value as PairingUiState.Preview
            assertTrue(expiredPreview.isExpired)
            assertFalse(expiredPreview.canContinue)
            assertEquals("", expiredPreview.deviceName)
            assertFalse(
                controller.startOrRetryEnrollment(
                    deviceName = "My phone",
                    clusterName = "Home",
                    saveEncryptedKey = { _, _ -> throw AssertionError("must not save key for expired invite") },
                ),
            )
            assertFalse(api.calls.contains("generateKeypair"))

            // 3. Non-admin invite sets read-only warning.
            api.parseInviteHandler = {
                ControlResult.Ok(
                    ParsedInvite(
                        master = "192.0.2.10:8088",
                        masterKeyHex = "22".repeat(32),
                        masterFingerprint = "aaaa-bbbb-cccc-dddd",
                        inviteId = "inv-ro",
                        expiresAt = 1_800_000_000L,
                        expired = false,
                        roles = listOf("client"),
                        requireApproval = true,
                    ),
                )
            }
            assertTrue(controller.checkInvite("oxs1-invite:readonly", hasExistingKey = false))
            val roPreview = controller.state.value as PairingUiState.Preview
            assertFalse(roPreview.isExpired)
            assertTrue(roPreview.showsReadOnlyWarning)
            assertTrue(roPreview.canContinue)
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun pairingSavesKeyBeforeRequestReusesKeyOnRetryAndHandlesCancelAndApproval() = runBlocking {
        val dir = tempFolder.newFolder("pair-flow")
        val api = FakeControlApi()
        val vault = KeyVault(dir, InMemoryCipherProvider())
        val store = ClusterStore(dir)
        val scope = CoroutineScope(SupervisorJob())
        val session = ControlSession(api, store, FakeClock(), scope, autoStartPolling = false)
        val controller = PairingController(session)

        try {
            val events = mutableListOf<String>()
            val capturedKeys = mutableListOf<ByteArray>()
            api.startEnrollHandler = { _, privKey, _, _, _, _ ->
                events.add("startEnroll")
                capturedKeys.add(privKey.copyOf())
                ControlResult.Ok(
                    EnrollState.Pending(
                        pendingId = "p-1",
                        pairingCode = "482913",
                        masterFingerprint = "aaaa-bbbb-cccc-dddd",
                        via = ConnectionVia.LAN,
                        connectedAddr = "192.0.2.10:8088",
                    ),
                )
            }

            assertTrue(controller.checkInvite("oxs1-invite:good", hasExistingKey = false))
            assertTrue(
                controller.startOrRetryEnrollment(
                    deviceName = "Owner Phone",
                    clusterName = "Lab Cluster",
                    saveEncryptedKey = { priv, masterHex ->
                        events.add("saveEncryptedKey")
                        vault.saveWithCipher(vault.prepareEncryptCipher(), priv, masterHex)
                    },
                ),
            )
            // Design 0130a §5 & §6: key MUST be stored encrypted BEFORE startEnroll.
            assertEquals(listOf("saveEncryptedKey", "startEnroll"), events)
            assertTrue(vault.hasKeyFile())

            val waiting = controller.state.value as PairingUiState.WaitingApproval
            assertTrue(waiting.keepScreenOn)
            assertEquals("482913", waiting.pairingCode)

            // Refused / failed transitions to Failed with canRetryWithSameKey = true.
            api.pollEnrollHandler = {
                ControlResult.Ok(EnrollState.Failed(ControlErrorKind.REFUSED, "rejected by admin"))
            }
            val failed = controller.pollOnce() as PairingUiState.Failed
            assertEquals("rejected by admin", failed.errorHeadline)
            assertTrue(failed.canRetryWithSameKey)

            // Retry with the SAME stored key (no new generateKeypair).
            val savedKey = vault.loadWithCipher(vault.prepareDecryptCipher())
            assertTrue(
                controller.startOrRetryEnrollment(
                    deviceName = failed.deviceName,
                    clusterName = failed.clusterName,
                    saveEncryptedKey = { _, _ -> throw AssertionError("retry must reuse existing key") },
                    existingKeyMaterial = savedKey,
                ),
            )
            assertEquals(2, capturedKeys.size)
            assertArrayEquals(capturedKeys[0], capturedKeys[1])
            assertEquals(1, api.calls.count { it == "generateKeypair" })

            // Cancel when already approved preserves key and finishes in Approved with owner cmd.
            api.cancelEnrollHandler = {
                ControlResult.Ok(
                    EnrollState.Enrolled(
                        memberId = "0123456789abcdef",
                        roles = listOf("admin", "client"),
                        masterKeyHex = "22".repeat(32),
                        masterFingerprint = "aaaa-bbbb-cccc-dddd",
                        lanAddr = "192.0.2.10:8088",
                        via = ConnectionVia.LAN,
                    ),
                )
            }
            val approved = controller.cancelAndDeleteKey(
                deleteEncryptedKey = { throw AssertionError("must not delete key when already approved") },
            ) as PairingUiState.Approved
            assertEquals("oxideswarm members owner 0123456789abcdef", approved.ownerCommand)
            assertNotNull(store.load())
            assertTrue(vault.hasKeyFile())

            // Cancel while truly pending deletes the key and shows the caveat notice.
            vault.deleteAll()
            store.delete()
            controller.resetToInviteEntry()
            assertTrue(controller.checkInvite("oxs1-invite:good2", hasExistingKey = false))
            assertTrue(
                controller.startOrRetryEnrollment(
                    deviceName = "Phone 2",
                    clusterName = "Lab",
                    saveEncryptedKey = { priv, masterHex ->
                        vault.saveWithCipher(vault.prepareEncryptCipher(), priv, masterHex)
                    },
                ),
            )
            api.cancelEnrollHandler = { ControlResult.Ok(EnrollState.Cancelled) }
            val afterCancel = controller.cancelAndDeleteKey(
                deleteEncryptedKey = { vault.deleteAll() },
            ) as PairingUiState.InviteEntry
            assertFalse(vault.hasKeyFile())
            assertEquals(PairingController.CANCELLED_KEY_DELETED_NOTICE, afterCancel.noticeMessage)
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun cancelWhileStartEnrollInFlightWaitsForStartDeletesKeyOnceAndStaysInviteEntry() = runBlocking {
        val dir = tempFolder.newFolder("pair-cancel-race")
        val api = FakeControlApi()
        val vault = KeyVault(dir, InMemoryCipherProvider())
        val store = ClusterStore(dir)
        val scope = CoroutineScope(SupervisorJob())
        val session = ControlSession(api, store, FakeClock(), scope, autoStartPolling = false)
        val controller = PairingController(session)

        try {
            val enteredStartEnroll = CompletableDeferred<Unit>()
            val releaseStartEnroll = CompletableDeferred<Unit>()
            val events = mutableListOf<String>()
            val deleteCount = AtomicInteger(0)

            api.startEnrollHandler = { _, _, _, _, _, _ ->
                events.add("startEnroll")
                enteredStartEnroll.complete(Unit)
                releaseStartEnroll.await()
                ControlResult.Ok(EnrollState.Connecting)
            }
            api.cancelEnrollHandler = {
                events.add("cancelEnroll")
                ControlResult.Ok(EnrollState.Cancelled)
            }

            assertTrue(controller.checkInvite("oxs1-invite:race", hasExistingKey = false))

            val startJob = async {
                controller.startOrRetryEnrollment(
                    deviceName = "Race Phone",
                    clusterName = "Lab",
                    saveEncryptedKey = { priv, masterHex ->
                        events.add("saveEncryptedKey")
                        vault.saveWithCipher(vault.prepareEncryptCipher(), priv, masterHex)
                    },
                )
            }

            enteredStartEnroll.await()
            assertTrue(controller.state.value is PairingUiState.WaitingApproval)
            assertTrue(vault.hasKeyFile())

            val cancelJob = async {
                controller.cancelAndDeleteKey(
                    deleteEncryptedKey = {
                        deleteCount.incrementAndGet()
                        vault.deleteAll()
                    },
                )
            }

            // Let cancelJob enter cancelAndDeleteKey and block on pairingMutex before releasing startEnroll.
            while ((controller.state.value as? PairingUiState.WaitingApproval)?.cancelling != true) {
                yield()
            }

            // Release the startEnroll gate after cancel is waiting on the pairing mutex.
            releaseStartEnroll.complete(Unit)

            val startAccepted = startJob.await()
            val cancelState = cancelJob.await()

            assertFalse(startAccepted)
            assertEquals(listOf("saveEncryptedKey", "startEnroll", "cancelEnroll"), events)
            assertEquals(1, deleteCount.get())
            assertFalse(vault.hasKeyFile())
            assertTrue(cancelState is PairingUiState.InviteEntry)
            assertTrue(controller.state.value is PairingUiState.InviteEntry)
            assertEquals(
                PairingController.CANCELLED_KEY_DELETED_NOTICE,
                (controller.state.value as PairingUiState.InviteEntry).noticeMessage,
            )
        } finally {
            scope.cancel()
        }
    }

    @Test
    fun cancelFromFailedCallsCancelPairingAndPreservesKeyIfAlreadyApproved() = runBlocking {
        val dir = tempFolder.newFolder("pair-cancel-failed")
        val api = FakeControlApi()
        val vault = KeyVault(dir, InMemoryCipherProvider())
        val store = ClusterStore(dir)
        val scope = CoroutineScope(SupervisorJob())
        val session = ControlSession(api, store, FakeClock(), scope, autoStartPolling = false)
        val controller = PairingController(session)

        try {
            // Case 1: Failed -> Cancel stops bridge session via cancelEnroll and deletes key once.
            api.startEnrollHandler = { _, _, _, _, _, _ ->
                ControlResult.Ok(EnrollState.Failed(ControlErrorKind.TIMEOUT, "timed out"))
            }
            var cancelCalls = 0
            api.cancelEnrollHandler = {
                cancelCalls += 1
                ControlResult.Ok(EnrollState.Cancelled)
            }
            assertTrue(controller.checkInvite("oxs1-invite:fail1", hasExistingKey = false))
            assertFalse(
                controller.startOrRetryEnrollment(
                    deviceName = "Phone A",
                    clusterName = "Lab",
                    saveEncryptedKey = { priv, masterHex ->
                        vault.saveWithCipher(vault.prepareEncryptCipher(), priv, masterHex)
                    },
                ),
            )
            assertTrue(controller.state.value is PairingUiState.Failed)
            assertTrue(vault.hasKeyFile())

            val afterCancel = controller.cancelAndDeleteKey(
                deleteEncryptedKey = { vault.deleteAll() },
            )
            assertEquals(1, cancelCalls)
            assertFalse(vault.hasKeyFile())
            assertTrue(afterCancel is PairingUiState.InviteEntry)

            // Case 2: Failed -> Cancel while approval arrived keeps the key and moves to Approved.
            assertTrue(controller.checkInvite("oxs1-invite:fail2", hasExistingKey = false))
            assertFalse(
                controller.startOrRetryEnrollment(
                    deviceName = "Phone B",
                    clusterName = "Lab",
                    saveEncryptedKey = { priv, masterHex ->
                        vault.saveWithCipher(vault.prepareEncryptCipher(), priv, masterHex)
                    },
                ),
            )
            assertTrue(controller.state.value is PairingUiState.Failed)
            api.cancelEnrollHandler = {
                cancelCalls += 1
                ControlResult.Ok(
                    EnrollState.Enrolled(
                        memberId = "abcdef0123456789",
                        roles = listOf("admin"),
                        masterKeyHex = "22".repeat(32),
                        masterFingerprint = "aaaa-bbbb-cccc-dddd",
                        lanAddr = "192.0.2.10:8088",
                        via = ConnectionVia.LAN,
                    ),
                )
            }
            val afterLateApproval = controller.cancelAndDeleteKey(
                deleteEncryptedKey = { throw AssertionError("must keep key when cancelEnroll returns Enrolled") },
            )
            assertEquals(2, cancelCalls)
            assertTrue(vault.hasKeyFile())
            assertNotNull(store.load())
            assertTrue(afterLateApproval is PairingUiState.Approved)
        } finally {
            scope.cancel()
        }
    }

    // =========================================================================
    // 4-tab presenter tests (Cluster, Requests, Members, This phone)
    // =========================================================================

    @Test
    fun presenterMapsAllFourTabsHidesSelfRevokeAndClearsDataWhenLocked() = runBlocking {
        val dir = tempFolder.newFolder("tabs-presenter")
        val api = FakeControlApi()
        val store = ClusterStore(dir)
        val clock = FakeClock(elapsedMs = 20_000L, wallMs = 1_767_225_800_000L)
        store.save(
            ClusterProfile(
                name = "Home\u202E Lab",
                lanAddr = "192.0.2.10:8088",
                memberId = api.identity.memberId,
                pairedAtEpochSec = 1_767_225_600L,
            ),
        )
        api.samplePending = listOf(
            PendingEnrollment(
                pendingId = "p-worker",
                memberId = "1111222233334444",
                publicKeyHex = "33".repeat(32),
                fingerprint = "3333-3333-3333-3333",
                name = "laptop-\u202E01",
                os = "macos",
                arch = "aarch64",
                roles = listOf("worker"),
                inviteId = "inv-1",
                masterFingerprint = "aaaa-bbbb-cccc-dddd",
                remoteAddr = "192.0.2.20:51000",
                requestedAt = 1_767_225_770L,
                expiresAt = 1_767_226_000L,
            ),
            PendingEnrollment(
                pendingId = "p-admin",
                memberId = "5555666677778888",
                publicKeyHex = "44".repeat(32),
                fingerprint = "4444-4444-4444-4444",
                name = "tablet-admin",
                os = "android",
                arch = "aarch64",
                roles = listOf("admin", "client"),
                inviteId = "inv-2",
                masterFingerprint = "aaaa-bbbb-cccc-dddd",
                remoteAddr = "192.0.2.21:51001",
                requestedAt = 1_767_225_740L,
                expiresAt = 1_767_226_000L,
            ),
        )
        api.sampleMembers = listOf(
            MemberItem(
                id = api.identity.memberId,
                name = "my-phone",
                publicKeyHex = api.identity.publicKeyHex,
                fingerprint = api.identity.fingerprint,
                roles = listOf("admin", "client"),
                enrolledAt = 1_767_225_600L,
                lastSeen = 1_767_225_795L,
            ),
            MemberItem(
                id = "fedcba9876543210",
                name = "gpu-box",
                publicKeyHex = "55".repeat(32),
                fingerprint = "5555-5555-5555-5555",
                roles = listOf("worker"),
                enrolledAt = 1_767_225_600L,
                lastSeen = 1_767_225_700L,
            ),
            MemberItem(
                id = "0011223344556677",
                name = "   ",
                publicKeyHex = "66".repeat(32),
                fingerprint = "6666-6666-6666-6666",
                roles = listOf("worker"),
                enrolledAt = 1_767_225_600L,
                lastSeen = 1_767_225_700L,
            ),
        )
        api.sampleStatus = api.sampleStatus.copy(
            runningTasks = 2,
            pendingTasks = 5,
            failedTasks = 1,
            workers = listOf(
                WorkerSummary(
                    name = "render-node",
                    cpuCores = 16,
                    ramMb = 32768,
                    hasGpu = true,
                    isSimulatedGpu = false,
                    gpuDeviceName = "RTX 5060 Ti",
                    vramMb = 16384,
                    tags = listOf("os:windows", "arch:x86_64", "state:busy", "slots:4"),
                ),
            ),
        )

        val scope = CoroutineScope(SupervisorJob())
        val session = ControlSession(api, store, clock, scope, autoStartPolling = false)
        try {
            session.initialize()
            val lockedModel = ControlTabsPresenter.build(
                session.state.value,
                pinnedMasterFingerprint = null,
                nowWallMs = clock.wallMs,
                timeZone = TimeZone.getTimeZone("UTC"),
            )
            assertFalse(lockedModel.isOpen)
            assertEquals(0, lockedModel.pendingBadgeCount)
            assertTrue(lockedModel.cluster.workers.isEmpty())
            assertTrue(lockedModel.requests.isEmpty())
            assertTrue(lockedModel.members.isEmpty())
            assertNull(lockedModel.thisPhone)

            val unlockRes = session.unlock(UnlockedKeyMaterial(ByteArray(32) { 7 }, "00".repeat(32)))
            assertTrue(unlockRes is ControlResult.Ok)
            assertTrue(session.pollOnce())

            val openModel = ControlTabsPresenter.build(
                session.state.value,
                pinnedMasterFingerprint = "6668-7aad-f862-bd77",
                nowWallMs = clock.wallMs,
                timeZone = TimeZone.getTimeZone("UTC"),
            )
            assertTrue(openModel.isOpen)
            assertEquals(2, openModel.pendingBadgeCount)

            // Cluster tab
            assertEquals("Connected over LAN", openModel.cluster.connectionHeadline)
            assertEquals(2, openModel.cluster.runningTasks)
            assertEquals(5, openModel.cluster.waitingTasks)
            assertEquals(1, openModel.cluster.failedTasks)
            assertEquals(1, openModel.cluster.workers.size)
            assertEquals("render-node", openModel.cluster.workers[0].displayName)
            assertEquals("windows / x86_64", openModel.cluster.workers[0].systemText)
            assertEquals("16 cores, 32 GB RAM", openModel.cluster.workers[0].coresAndRamText)
            assertEquals("RTX 5060 Ti (16384 MB VRAM)", openModel.cluster.workers[0].gpuText)

            // Requests tab
            val workerReq = openModel.requests[0]
            assertEquals("laptop-01", workerReq.displayName)
            assertFalse(workerReq.requiresOwnerConfirmation)
            assertNull(workerReq.adminWarningText)
            val adminReq = openModel.requests[1]
            assertTrue(adminReq.requiresOwnerConfirmation)
            assertEquals(ControlTabsPresenter.ADMIN_APPROVAL_WARNING, adminReq.adminWarningText)

            // Members tab: self has canRevoke = false; other member has canRevoke = true;
            // unnamed member displays "(unnamed)" but editableName starts empty.
            val selfRow = openModel.members.first { it.isThisPhone }
            val namedOtherRow = openModel.members.first { it.raw.id == "fedcba9876543210" }
            val unnamedRow = openModel.members.first { it.raw.id == "0011223344556677" }
            assertFalse(selfRow.canRevoke)
            assertTrue(namedOtherRow.canRevoke)
            assertEquals("gpu-box", namedOtherRow.displayName)
            assertEquals("gpu-box", namedOtherRow.editableName)
            assertEquals("(unnamed)", unnamedRow.displayName)
            assertEquals("", unnamedRow.editableName)

            // This phone tab
            val tp = openModel.thisPhone!!
            assertEquals("Home Lab", tp.clusterName)
            assertEquals(api.identity.fingerprint, tp.phoneKeyFingerprint)
            assertEquals("6668-7aad-f862-bd77", tp.masterKeyFingerprint)
            assertEquals("2026-01-01 00:00", tp.pairedOnText)
            assertEquals("oxideswarm members owner ${api.identity.memberId}", tp.ownerCommand)

            // Lock wipes all lists immediately.
            session.lockNow()
            assertTrue(session.state.value is SessionState.Locked)
            val relocked = ControlTabsPresenter.build(
                session.state.value,
                pinnedMasterFingerprint = null,
                nowWallMs = clock.wallMs,
            )
            assertFalse(relocked.isOpen)
            assertEquals(0, relocked.pendingBadgeCount)
            assertTrue(relocked.requests.isEmpty())
            assertTrue(relocked.members.isEmpty())
            assertTrue(relocked.cluster.workers.isEmpty())
        } finally {
            scope.cancel()
        }
    }
}
