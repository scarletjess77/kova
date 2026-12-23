package app.kova.client

/**
 * One consumer on a Rust blocking thread. The queue lives as long as the process,
 * including while Android has destroyed the activity and all its plugin calls.
 */
object Actions {
    const val CONNECT = "connect"
    const val DISCONNECT = "disconnect"
    const val WINDOW = "window"

    internal val queue = ActionQueue()
}

/** Keep only the latest value of each kind. Closing the window must not prevent
 *  disconnects, changes of network or DNS updates from reaching Rust. */
internal class ActionQueue {
    private val lock = Object()
    private var ready = false
    private var reopen = false
    private var connect = false
    private var disconnect = false
    private var restored = false
    private var network: String? = null
    private var dns: String? = null

    fun window(open: Boolean, recreate: Boolean = false) = synchronized(lock) {
        ready = open
        reopen = recreate
        lock.notifyAll()
    }

    /** Whether a window is ready for a connect request. */
    fun send(action: String): Boolean = synchronized(lock) {
        when {
            action == Actions.CONNECT -> connect = true
            action == Actions.DISCONNECT -> {
                connect = false
                disconnect = true
            }
            action == "network:back" -> restored = true
            action.startsWith("network:") -> network = action
            action.startsWith("dns:") -> dns = action
        }
        lock.notifyAll()
        ready
    }

    fun take(): String {
        synchronized(lock) {
            while (true) {
                when {
                    disconnect -> {
                        disconnect = false
                        return Actions.DISCONNECT
                    }
                    reopen -> {
                        reopen = false
                        return Actions.WINDOW
                    }
                    connect && ready -> {
                        connect = false
                        return Actions.CONNECT
                    }
                    restored -> {
                        restored = false
                        return "network:back"
                    }
                    network != null -> return network!!.also { network = null }
                    dns != null -> return dns!!.also { dns = null }
                    else -> lock.wait()
                }
            }
        }
    }
}
