package com.oxideswarm.worker

import com.oxideswarm.worker.runner.WorkerConnectionState
import com.oxideswarm.worker.runner.WorkerState
import com.oxideswarm.worker.runner.WorkerStatusMapper
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class WorkerStatusMapperTest {

    @Test
    fun mapsStartingStateBeforeRegistration() {
        val json = """{"status":"STARTING","connection_state":"starting","connected":false,"reason":null,"active_tasks":0,"tasks_started":0,"worker_id":"w-1","telemetry":{"battery_temperature":null,"battery_temperature_display":"unknown"}}"""
        val view = WorkerStatusMapper.parseStatusJson(json, "192.0.2.10:8088")
        assertEquals(WorkerConnectionState.STARTING, view.connectionState)
        assertEquals(WorkerState.STARTING, view.workerState)
        assertEquals("STARTING", view.statusLabel)
        assertTrue(view.detail.contains("Connecting"))
        assertEquals("unknown", view.batteryTempDisplay)
    }

    @Test
    fun mapsConnectedRunningStateOnlyWhenRegistered() {
        val json = """{"status":"RUNNING","connection_state":"connected","connected":true,"reason":null,"active_tasks":2,"tasks_started":9,"link_kind":"tcp","worker_id":"w-1","telemetry":{"battery_temperature":36.5,"battery_temperature_display":"36.5 C"}}"""
        val view = WorkerStatusMapper.parseStatusJson(json, "192.0.2.10:8088")
        assertEquals(WorkerConnectionState.CONNECTED, view.connectionState)
        assertEquals(WorkerState.RUNNING, view.workerState)
        assertEquals("RUNNING", view.statusLabel)
        assertEquals(2, view.activeTasks)
        assertEquals(9, view.totalTasks)
        assertEquals("36.5 C", view.batteryTempDisplay)
        assertTrue(view.detail.contains("Connected (tcp)"))
        assertNull(view.reason)
    }

    @Test
    fun mapsRefusedStateWithReason() {
        val json = """{"status":"REFUSED: Authentication failed: wrong cluster secret","connection_state":"refused","connected":false,"reason":"Authentication failed: wrong cluster secret","active_tasks":0,"tasks_started":0,"worker_id":"w-1","telemetry":{"battery_temperature":null}}"""
        val view = WorkerStatusMapper.parseStatusJson(json, "192.0.2.10:8088")
        assertEquals(WorkerConnectionState.REFUSED, view.connectionState)
        assertEquals(WorkerState.ERROR, view.workerState)
        assertEquals("REFUSED", view.statusLabel)
        assertEquals("Authentication failed: wrong cluster secret", view.reason)
        assertTrue(view.detail.contains("wrong cluster secret"))
        assertTrue(view.notificationDetail.contains("wrong cluster secret"))
        assertEquals("unknown", view.batteryTempDisplay)
    }

    @Test
    fun mapsLostStateWithReason() {
        val json = """{"status":"LOST","connection_state":"lost","connected":false,"reason":"Connection refused (os error 111)","active_tasks":0,"tasks_started":3,"worker_id":"w-1","telemetry":{"battery_temperature":-1.0}}"""
        val view = WorkerStatusMapper.parseStatusJson(json, "192.0.2.10:8088")
        assertEquals(WorkerConnectionState.LOST, view.connectionState)
        assertEquals(WorkerState.ERROR, view.workerState)
        assertEquals("LOST", view.statusLabel)
        assertEquals("Connection refused (os error 111)", view.reason)
        assertTrue(view.detail.contains("Connection refused"))
        // Legacy -1.0 sentinel must NEVER render as -1.0.
        assertEquals("unknown", view.batteryTempDisplay)
        assertFalse(view.detail.contains("-1.0"))
    }

    @Test
    fun mapsSleepingStateDuringDeviceIdle() {
        val json = """{"status":"SLEEPING","connection_state":"sleeping","connected":false,"reason":"system sleep","active_tasks":0,"tasks_started":4,"worker_id":"w-1","telemetry":{"battery_temperature":35.0,"battery_temperature_display":"35.0 C"}}"""
        val view = WorkerStatusMapper.parseStatusJson(json, "192.0.2.10:8088")
        assertEquals(WorkerConnectionState.SLEEPING, view.connectionState)
        assertEquals(WorkerState.STARTING, view.workerState)
        assertEquals("SLEEPING", view.statusLabel)
        assertEquals("system sleep", view.reason)
        assertTrue(view.detail.contains("Sleeping"))
        assertEquals("Sleeping | 192.0.2.10:8088", view.notificationTitle)
    }

    @Test
    fun mapsStoppedAndEmptyJsonCleanly() {
        val stopped = WorkerStatusMapper.parseStatusJson(
            """{"status":"STOPPED","connection_state":"stopped","connected":false,"active_tasks":0,"tasks_started":0}""",
            "P2P ticket"
        )
        assertEquals(WorkerConnectionState.STOPPED, stopped.connectionState)
        assertEquals(WorkerState.STOPPED, stopped.workerState)
        assertEquals("STOPPED", stopped.statusLabel)

        val empty = WorkerStatusMapper.parseStatusJson("{}", "P2P ticket")
        assertEquals(WorkerConnectionState.STOPPED, empty.connectionState)
        assertEquals(WorkerState.STOPPED, empty.workerState)
    }

    @Test
    fun formatTemperatureNeverOutputsMinusOneForUnknown() {
        assertEquals("unknown", WorkerStatusMapper.formatTemperature(null))
        assertEquals("unknown", WorkerStatusMapper.formatTemperature(Double.NaN))
        assertEquals("unknown", WorkerStatusMapper.formatTemperature(-1.0))
        assertEquals("unknown", WorkerStatusMapper.formatTemperature(-55.0))
        assertEquals("unknown", WorkerStatusMapper.formatTemperature(130.0))
        assertEquals("0.0 C", WorkerStatusMapper.formatTemperature(0.0))
        assertEquals("38.2 C", WorkerStatusMapper.formatTemperature(38.2))
    }
}
