package app.kova.client

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Test

class ActionQueueTest {
    @Test(timeout = 2000)
    fun networkEventsAndDisconnectStillWorkAfterSwipeAway() {
        val actions = ActionQueue()
        actions.window(open = true)
        actions.window(open = false)
        actions.send("network:mobile")
        assertEquals("network:mobile", actions.take())
        actions.send("network:back")
        actions.send("network:wifi")
        actions.send("dns:192.0.2.1")
        assertEquals("network:back", actions.take())
        assertEquals("network:wifi", actions.take())
        assertEquals("dns:192.0.2.1", actions.take())
        actions.send(Actions.DISCONNECT)
        assertEquals(Actions.DISCONNECT, actions.take())
    }

    @Test(timeout = 2000)
    fun alwaysOnConnectWaitsForRecreatedWindow() {
        val actions = ActionQueue()
        assertFalse(actions.send(Actions.CONNECT))
        actions.send("network:wifi")
        assertEquals("network:wifi", actions.take())
        actions.window(open = true, recreate = true)
        assertEquals(Actions.WINDOW, actions.take())
        assertEquals(Actions.CONNECT, actions.take())
    }

    @Test(timeout = 2000)
    fun tileConnectKeepsWindowAndEarlierDisconnect() {
        val actions = ActionQueue()
        actions.send(Actions.DISCONNECT)
        actions.window(open = true, recreate = true)
        actions.send(Actions.CONNECT)
        assertEquals(Actions.DISCONNECT, actions.take())
        assertEquals(Actions.WINDOW, actions.take())
        assertEquals(Actions.CONNECT, actions.take())
    }

    @Test(timeout = 2000)
    fun revokeCancelsPendingConnectEvenWithNewNetworkEvents() {
        val actions = ActionQueue()
        actions.send(Actions.CONNECT)
        actions.send(Actions.DISCONNECT)
        actions.send("network:mobile")
        actions.send("network:wifi")
        actions.window(open = true)
        assertEquals(Actions.DISCONNECT, actions.take())
        assertEquals("network:wifi", actions.take())
    }
}
