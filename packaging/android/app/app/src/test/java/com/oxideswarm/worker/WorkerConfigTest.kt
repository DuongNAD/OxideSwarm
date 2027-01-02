package com.oxideswarm.worker

import com.oxideswarm.worker.runner.WorkerConfig
import com.oxideswarm.worker.runner.WorkerState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class WorkerConfigTest {
    @Test
    fun defaultConfigUsesExpectedHeartbeatAndNullOptionalFields() {
        val cfg = WorkerConfig(
            masterAddress = "127.0.0.1:8088",
            workerName = "android-test",
            cores = 4,
            ramMb = 4096L,
            simulateGpu = false
        )
        assertEquals("127.0.0.1:8088", cfg.masterAddress)
        assertEquals(3L, cfg.heartbeatIntervalSecs)
        assertNull(cfg.p2pTicket)
        assertNull(cfg.clusterSecret)
        assertEquals(4, WorkerState.values().size)
    }
}
