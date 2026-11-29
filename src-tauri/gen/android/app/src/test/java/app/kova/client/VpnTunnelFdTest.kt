package app.kova.client

import java.io.Closeable
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class VpnTunnelFdTest {
    @Test
    fun failedEstablishStopsAnInactiveService() {
        val error = IllegalStateException("No eligible apps")
        var stopService: Boolean? = null

        val fd = openTunnelFd<TestTunnel>(
            wasActive = false,
            establish = { throw error },
            promote = {},
            detach = { it.detach() },
        ) { failure, stop ->
            assertSame(error, failure)
            stopService = stop
        }

        assertNull(fd)
        assertEquals(true, stopService)
    }

    @Test
    fun failedEstablishPreservesThePreviousInterface() {
        var stopService: Boolean? = null

        val fd = openTunnelFd<TestTunnel>(
            wasActive = true,
            establish = { error("Android rejected the replacement") },
            promote = {},
            detach = { it.detach() },
        ) { _, stop -> stopService = stop }

        assertNull(fd)
        assertEquals(false, stopService)
    }

    @Test
    fun failedForegroundPromotionClosesTheReplacementAndReportsTheError() {
        val tunnel = TestTunnel()
        val error = SecurityException("Foreground service denied")
        var stopService: Boolean? = null

        val fd = openTunnelFd(
            wasActive = true,
            establish = { tunnel },
            promote = { throw error },
            detach = { throw AssertionError("Descriptor detached after promotion failed") },
        ) { failure, stop ->
            assertSame(error, failure)
            assertTrue(tunnel.closed)
            stopService = stop
        }

        assertNull(fd)
        assertEquals(true, stopService)
    }

    @Test
    fun failedDetachClosesTheReplacementBeforeStoppingTheService() {
        val tunnel = TestTunnel()
        var stopService: Boolean? = null

        val fd = openTunnelFd(
            wasActive = true,
            establish = { tunnel },
            promote = {},
            detach = { error("Could not detach the descriptor") },
        ) { _, stop ->
            assertTrue(tunnel.closed)
            stopService = stop
        }

        assertNull(fd)
        assertEquals(true, stopService)
    }

    @Test
    fun successfulDetachReturnsTheDescriptor() {
        val tunnel = TestTunnel()
        var promoted = false

        val fd = openTunnelFd(
            wasActive = false,
            establish = { tunnel },
            promote = { promoted = true },
            detach = {
                assertTrue(promoted)
                it.detach()
            },
        ) { error, _ -> throw AssertionError(error) }

        assertEquals(42, fd)
        assertTrue(tunnel.closed)
    }

    private class TestTunnel : Closeable {
        var closed = false
            private set

        fun detach(): Int {
            check(!closed)
            return 42
        }

        override fun close() {
            closed = true
        }
    }
}
