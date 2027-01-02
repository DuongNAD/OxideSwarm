package com.oxideswarm.control.ui

import com.oxideswarm.control.api.ConnectionVia
import com.oxideswarm.control.api.MemberItem
import com.oxideswarm.control.api.PendingEnrollment
import com.oxideswarm.control.session.SessionState
import java.util.TimeZone

/**
 * Pure-Kotlin presentation mapper for the four main tabs of OxideSwarm Control
 * (**Cluster**, **Requests**, **Members**, **This phone**, design 0130a §5).
 *
 * Guarantees:
 * - Every remote-supplied name/OS/arch string is sanitized to plain text `<= 64` chars.
 * - When the session is locked or unpaired, all lists are strictly empty and the pending badge is 0.
 * - This phone's own entry in Members sets `canRevoke = false`.
 * - Admin pending enrollments set `requiresOwnerConfirmation = true` with the exact §5 warning.
 */
data class WorkerRowUiModel(
    val displayName: String,
    val systemText: String,
    val coresAndRamText: String,
    val gpuText: String,
    val loadText: String,
)

data class ClusterTabUiModel(
    val connectionHeadline: String,
    val connectionSubtitle: String?,
    val dataAgeText: String?,
    val error: ControlUiFormatter.FormattedError?,
    val showTryNow: Boolean,
    val runningTasks: Int,
    val waitingTasks: Int,
    val failedTasks: Int,
    val hasData: Boolean,
    val goneWorkerNames: List<String>,
    val workers: List<WorkerRowUiModel>,
)

data class RequestRowUiModel(
    val raw: PendingEnrollment,
    val displayName: String,
    val systemText: String,
    val rolesText: String,
    val ageText: String,
    val requiresOwnerConfirmation: Boolean,
    val adminWarningText: String?,
)

data class MemberRowUiModel(
    val raw: MemberItem,
    val displayName: String,
    val editableName: String,
    val rolesText: String,
    val lastSeenText: String,
    val isThisPhone: Boolean,
    val canRevoke: Boolean,
)

data class ThisPhoneTabUiModel(
    val clusterName: String,
    val phoneKeyFingerprint: String,
    val masterKeyFingerprint: String,
    val pairedOnText: String,
    val memberId: String,
    val ownerCommand: String,
)

data class ControlTabsUiModel(
    val isOpen: Boolean,
    val pendingBadgeCount: Int,
    val cluster: ClusterTabUiModel,
    val requests: List<RequestRowUiModel>,
    val members: List<MemberRowUiModel>,
    val thisPhone: ThisPhoneTabUiModel?,
)

object ControlTabsPresenter {
    const val ADMIN_APPROVAL_WARNING: String =
        "This device will be able to approve and remove others."

    fun build(
        state: SessionState,
        pinnedMasterFingerprint: String?,
        nowWallMs: Long,
        timeZone: TimeZone = TimeZone.getDefault(),
    ): ControlTabsUiModel {
        if (state !is SessionState.Open) {
            return ControlTabsUiModel(
                isOpen = false,
                pendingBadgeCount = 0,
                cluster = ClusterTabUiModel(
                    connectionHeadline = "Locked",
                    connectionSubtitle = null,
                    dataAgeText = null,
                    error = null,
                    showTryNow = false,
                    runningTasks = 0,
                    waitingTasks = 0,
                    failedTasks = 0,
                    hasData = false,
                    goneWorkerNames = emptyList(),
                    workers = emptyList(),
                ),
                requests = emptyList(),
                members = emptyList(),
                thisPhone = null,
            )
        }

        val data = state.data
        val formattedErr = state.lastError?.let { ControlUiFormatter.formatError(it, timeZone) }

        val connHeadline = when {
            formattedErr != null -> formattedErr.headline
            state.connection.via == ConnectionVia.LAN -> "Connected over LAN"
            state.connection.via == ConnectionVia.P2P -> "Connected over P2P"
            else -> "Connecting..."
        }
        val connSubtitle = when {
            formattedErr != null -> formattedErr.lastConnectedText
            !state.connection.connectedAddr.isNullOrBlank() ->
                ControlUiFormatter.sanitizeDisplayText(state.connection.connectedAddr)
            else -> null
        }
        val dataAge = data?.let {
            "Updated ${ControlUiFormatter.formatRelativeAgeFromMillis(it.updatedAtWallMs, nowWallMs)}"
        }

        val workerRows = data?.status?.workers.orEmpty().map { w ->
            WorkerRowUiModel(
                displayName = ControlUiFormatter.sanitizeDisplayText(w.name).ifEmpty { "(unnamed)" },
                systemText = ControlUiFormatter.formatWorkerSystem(w),
                coresAndRamText = ControlUiFormatter.formatWorkerCoresAndRam(w),
                gpuText = ControlUiFormatter.formatWorkerGpu(w),
                loadText = ControlUiFormatter.formatWorkerLoad(w),
            )
        }
        val goneNames = state.goneWorkers
            .map { ControlUiFormatter.sanitizeDisplayText(it.workerName) }
            .filter { it.isNotEmpty() }

        val clusterModel = ClusterTabUiModel(
            connectionHeadline = connHeadline,
            connectionSubtitle = connSubtitle,
            dataAgeText = dataAge,
            error = formattedErr,
            showTryNow = formattedErr != null,
            runningTasks = data?.status?.runningTasks ?: 0,
            waitingTasks = data?.status?.pendingTasks ?: 0,
            failedTasks = data?.status?.failedTasks ?: 0,
            hasData = data != null,
            goneWorkerNames = goneNames,
            workers = workerRows,
        )

        val requestRows = data?.pending.orEmpty().map { p ->
            val os = ControlUiFormatter.sanitizeDisplayText(p.os)
            val arch = ControlUiFormatter.sanitizeDisplayText(p.arch)
            val sys = listOf(os, arch).filter { it.isNotEmpty() }.joinToString(" / ")
                .ifEmpty { "Unknown system" }
            val roles = p.roles
                .map { ControlUiFormatter.sanitizeDisplayText(it, 24) }
                .filter { it.isNotEmpty() }
                .joinToString(", ")
                .ifEmpty { "worker" }
            RequestRowUiModel(
                raw = p,
                displayName = ControlUiFormatter.sanitizeDisplayText(p.name).ifEmpty { "(unnamed)" },
                systemText = sys,
                rolesText = roles,
                ageText = ControlUiFormatter.formatRelativeAgeFromSeconds(p.requestedAt, nowWallMs),
                requiresOwnerConfirmation = p.grantsAdmin,
                adminWarningText = if (p.grantsAdmin) ADMIN_APPROVAL_WARNING else null,
            )
        }

        val selfMemberId = state.identity.memberId
        val memberRows = data?.members.orEmpty().map { m ->
            val isSelf = m.id == selfMemberId
            val roles = m.roles
                .map { ControlUiFormatter.sanitizeDisplayText(it, 24) }
                .filter { it.isNotEmpty() }
                .joinToString(", ")
                .ifEmpty { "member" }
            val sanitizedName = ControlUiFormatter.sanitizeDisplayText(m.name)
            MemberRowUiModel(
                raw = m,
                displayName = sanitizedName.ifEmpty { "(unnamed)" },
                editableName = sanitizedName,
                rolesText = roles,
                lastSeenText = ControlUiFormatter.formatRelativeAgeFromSeconds(m.lastSeen, nowWallMs),
                isThisPhone = isSelf,
                canRevoke = !isSelf,
            )
        }

        val thisPhone = ThisPhoneTabUiModel(
            clusterName = ControlUiFormatter.sanitizeDisplayText(state.profile.name).ifEmpty { "OxideSwarm" },
            phoneKeyFingerprint = ControlUiFormatter.sanitizeDisplayText(state.identity.fingerprint, 32),
            masterKeyFingerprint = ControlUiFormatter.sanitizeDisplayText(
                pinnedMasterFingerprint ?: "",
                32,
            ).ifEmpty { "Unavailable" },
            pairedOnText = ControlUiFormatter.formatDateTimeSeconds(
                state.profile.pairedAtEpochSec,
                timeZone,
            ),
            memberId = ControlUiFormatter.sanitizeDisplayText(state.identity.memberId, 32),
            ownerCommand = ControlUiFormatter.ownerCommandForMember(state.identity.memberId),
        )

        return ControlTabsUiModel(
            isOpen = true,
            pendingBadgeCount = requestRows.size,
            cluster = clusterModel,
            requests = requestRows,
            members = memberRows,
            thisPhone = thisPhone,
        )
    }
}
