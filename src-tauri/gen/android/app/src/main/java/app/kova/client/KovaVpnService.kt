package app.kova.client

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.VpnService
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.util.Log
import androidx.core.app.NotificationCompat
import java.io.Closeable

/**
 * The VPN interface. Android routes the chosen apps' traffic into it; Mihomo, started by
 * the Rust side, reads and answers it through the descriptor this service hands over.
 * Kova's own traffic, the cores' included, is kept out of the VPN so it can reach the
 * servers.
 */
class KovaVpnService : VpnService() {
    private class OpenRequest(val args: TunnelArgs, val done: (Int?, String?) -> Unit)

    companion object {
        /** The interface is up. Turns false when Kova closes it or Android takes it away. */
        @Volatile
        var active = false
            private set

        /** The notification's Disconnect button. */
        const val ACTION_STOP = "app.kova.client.STOP"

        /** DNS servers of the network the phone is on, read when the VPN comes up. */
        @Volatile
        var networkDns: List<String> = emptyList()
            private set

        private var instance: KovaVpnService? = null
        private var pending: OpenRequest? = null
        private const val CHANNEL = "vpn"
        private const val NOTIFICATION_ID = 1

        fun open(context: Context, args: TunnelArgs, done: (Int?, String?) -> Unit) {
            // Android finishes a stopping instance before starting the service again.
            pending?.done?.invoke(null, "Superseded by a newer connection attempt")
            pending = OpenRequest(args, done)
            try {
                checkNotNull(context.startService(Intent(context, KovaVpnService::class.java))) { "Could not start the VPN service" }
            } catch (e: Exception) {
                pending = null
                instance?.takeUnless { active }?.shutdown()
                done(null, e.message ?: e.toString())
            }
        }

        fun close() {
            val attempt = pending
            pending = null
            instance?.shutdown()
            attempt?.done?.invoke(null, "VPN connection cancelled")
        }

        /** Show the node in use and the speeds in the notification. */
        fun setDetails(node: String, speeds: String) {
            instance?.takeIf { active }?.apply {
                this.node = node
                this.speeds = speeds
                refreshNotification()
            }
        }

        /** Redraw what shows Kova's state outside its window: the tile and the widget. */
        fun stateChanged(context: Context) {
            KovaTileService.refresh(context)
            KovaWidget.refresh(context)
        }

        /**
         * Disconnect from outside the window (the tile, the notification): through Kova,
         * so the core stops too, or when Kova isn't there to ask, by closing the VPN.
         */
        fun requestStop() {
            // With Kova's window closed the Rust side can stop its cores but can't reach
            // this service, so the VPN closes here too.
            val delivered = Actions.send(Actions.DISCONNECT, keep = false)
            if (!delivered || !MainActivity.isOpen()) close()
        }
    }

    private var waiting = false
    private var label = ""
    /** The node in use and the current speeds, from the Rust side while connected. */
    private var node = ""
    private var speeds = ""

    override fun onCreate() {
        super.onCreate()
        instance = this
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            requestStop()
            return START_NOT_STICKY
        }
        val attempt = pending
        if (intent?.action == SERVICE_INTERFACE) {
            if (attempt == null && !active) waitForKova(startId)
        } else if (attempt != null) {
            pending = null
            establishTunnel(attempt, startId)
        } else if (!active && !waiting) {
            // The app cancelled its request before Android delivered the start.
            shutdown(startId)
        }
        return START_NOT_STICKY
    }

    private fun waitForKova(startId: Int) {
        // Android started its always-on VPN. Keep the waiting notification while Kova
        // opens, since Android may refuse to open the activity from the background.
        try {
            promoteToForeground(waiting = true)
        } catch (e: Exception) {
            shutdown(startId)
            Log.w("KovaVpnService", "Could not start the always-on VPN service", e)
            return
        }
        waiting = true
        if (!Actions.send(Actions.CONNECT, keep = true)) {
            try {
                startActivity(MainActivity.connectIntent(this).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
            } catch (_: Exception) {
            }
        }
    }

    private fun establishTunnel(attempt: OpenRequest, startId: Int) {
        val fd = openTunnelFd(
            wasActive = active,
            establish = { buildTunnel(attempt.args) },
            promote = {
                label = attempt.args.label
                node = ""
                speeds = ""
                // Should Android refuse, the VPN still works, only with less protection.
                try {
                    promoteToForeground(waiting = false)
                } catch (e: Exception) {
                    Log.w("KovaVpnService", "Connected without a foreground service", e)
                }
            },
            detach = ParcelFileDescriptor::detachFd,
        ) { error, stopService ->
            if (stopService) shutdown(startId)
            attempt.done(null, error.message ?: error.toString())
        } ?: return

        waiting = false
        networkDns = runCatching {
            getSystemService(ConnectivityManager::class.java)?.let { underlyingDns(it, it.activeNetwork) }.orEmpty()
        }.getOrDefault(emptyList())
        active = true
        stateChanged(this)
        watchNetwork()
        // From here the descriptor belongs to the Rust side, which closes it.
        attempt.done(fd, null)
    }

    private fun buildTunnel(args: TunnelArgs): ParcelFileDescriptor {
        val b = Builder()
            .setSession("Kova")
            .setMtu(args.mtu)
            .addAddress("172.19.0.1", 30)
            .addRoute("0.0.0.0", 0)
            .addDnsServer("172.19.0.2")
        // IPv6 always goes into the VPN, also with IPv6 off in Kova: a VPN that
        // doesn't take it leaves the phone's IPv6 traffic going around it.
        b.addAddress("fdfe:dcba:9876::1", 126)
        b.addRoute("::", 0)
        // Android takes either a list of apps to include or a list to leave out. Apps
        // uninstalled since they were chosen are skipped.
        if (args.mode == "only") {
            val included = args.apps.count { p ->
                try {
                    b.addAllowedApplication(p)
                    true
                } catch (_: PackageManager.NameNotFoundException) {
                    false
                }
            }
            check(included != 0) { "None of the apps chosen for the VPN is installed. Choose apps in Settings" }
        } else {
            if (args.mode == "except") {
                for (p in args.apps) {
                    try {
                        b.addDisallowedApplication(p)
                    } catch (_: PackageManager.NameNotFoundException) {
                    }
                }
            }
            b.addDisallowedApplication(packageName)
        }
        if (Build.VERSION.SDK_INT >= 29) b.setMetered(false)
        return checkNotNull(b.establish()) {
            "Android did not allow the VPN. If another app is set as always-on VPN, turn that off first"
        }
    }

    override fun onRevoke() {
        // Android can revoke the VPN from a Binder thread.
        Handler(Looper.getMainLooper()).post {
            if (instance === this) close()
        }
    }

    override fun onDestroy() {
        stopWatchingNetwork()
        if (instance === this) {
            active = false
            networkDns = emptyList()
            instance = null
        }
        stateChanged(this)
        super.onDestroy()
    }

    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private var lastNetwork: String? = null
    private var networkLost = false
    private var lastDns: List<String>? = null

    /** The DNS servers of [network], unless it is a VPN (Kova's own included). */
    private fun underlyingDns(cm: ConnectivityManager, network: Network?, lp: LinkProperties? = null): List<String> {
        if (network == null) return emptyList()
        return try {
            if (cm.getNetworkCapabilities(network)?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true) return emptyList()
            (lp ?: cm.getLinkProperties(network))?.dnsServers.orEmpty()
                .filter { !it.isLinkLocalAddress && !it.isLoopbackAddress && !it.isAnyLocalAddress }
                .mapNotNull { it.hostAddress?.substringBefore('%') }
        } catch (_: Exception) {
            emptyList()
        }
    }

    /**
     * Tell Kova when the phone moves between Wi-Fi and mobile data, so it can use another
     * server on mobile data. Kova itself is outside its own VPN, so its default network
     * is the real one.
     */
    private fun watchNetwork() {
        stopWatchingNetwork()
        val cm = runCatching { getSystemService(ConnectivityManager::class.java) }.getOrNull() ?: return
        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                // Usually the real network, as Kova is outside its own VPN. Some Android
                // versions report the VPN instead; from Android 10 that one also carries
                // the transport underneath it. With neither, it can't be told: skip.
                val kind = when {
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "mobile"
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) || caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "wifi"
                    else -> return
                }
                if (kind != lastNetwork) {
                    lastNetwork = kind
                    Actions.send("network:$kind", keep = true)
                }
            }

            // No network at all (airplane mode, a tunnel): when one is back the core's
            // connections are dead, though it is usually the same kind of network as before.
            override fun onLost(network: Network) {
                networkLost = true
                lastNetwork = null
            }

            override fun onAvailable(network: Network) {
                if (networkLost) {
                    networkLost = false
                    Actions.send("network:back", keep = true)
                }
            }

            // Some Wi-Fi networks answer DNS only from their own servers: Kova uses them
            // too for the sites that go direct.
            override fun onLinkPropertiesChanged(network: Network, lp: LinkProperties) {
                val dns = underlyingDns(cm, network, lp)
                if (dns.isNotEmpty() && dns != lastDns) {
                    lastDns = dns
                    Actions.send("dns:" + dns.joinToString(","), keep = true)
                }
            }
        }
        try {
            cm.registerDefaultNetworkCallback(callback)
            networkCallback = callback
        } catch (_: Exception) {
        }
    }

    private fun stopWatchingNetwork() {
        val callback = networkCallback ?: return
        networkCallback = null
        lastNetwork = null
        networkLost = false
        lastDns = null
        try {
            getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(callback)
        } catch (_: Exception) {
        }
    }

    private fun shutdown(startId: Int? = null) {
        active = false
        waiting = false
        networkDns = emptyList()
        stopWatchingNetwork()
        stopForeground(STOP_FOREGROUND_REMOVE)
        if (startId == null) stopSelf() else stopSelf(startId)
        stateChanged(this)
    }

    private fun refreshNotification() {
        try {
            getSystemService(NotificationManager::class.java).notify(NOTIFICATION_ID, buildNotification(waiting = false))
        } catch (_: Exception) {
        }
    }

    private fun buildNotification(waiting: Boolean): android.app.Notification {
        val manager = getSystemService(NotificationManager::class.java)
        if (Build.VERSION.SDK_INT >= 26) {
            manager.createNotificationChannel(NotificationChannel(CHANNEL, "VPN", NotificationManager.IMPORTANCE_LOW))
        }
        val launch = if (waiting) MainActivity.connectIntent(this) else Intent(this, MainActivity::class.java)
        val open = PendingIntent.getActivity(this, 0, launch, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val state = when {
            waiting -> getString(R.string.vpn_waiting)
            label.isNotEmpty() -> getString(R.string.vpn_on_profile, label)
            else -> getString(R.string.vpn_on)
        }
        val builder = NotificationCompat.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(if (!waiting && node.isNotEmpty()) "Kova · $node" else "Kova")
            .setContentText(if (!waiting && speeds.isNotEmpty()) "$state · $speeds" else state)
            .setContentIntent(open)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setShowWhen(false)
        if (!waiting) {
            val stop = PendingIntent.getService(this, 1, Intent(this, KovaVpnService::class.java).setAction(ACTION_STOP), PendingIntent.FLAG_IMMUTABLE)
            builder.addAction(0, getString(R.string.disconnect), stop)
        }
        return builder.build()
    }

    private fun promoteToForeground(waiting: Boolean) {
        try {
            val notification = buildNotification(waiting)
            if (Build.VERSION.SDK_INT >= 34) {
                startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SYSTEM_EXEMPTED)
            } else {
                startForeground(NOTIFICATION_ID, notification)
            }
        } catch (e: Exception) {
            throw IllegalStateException("Could not start the VPN in the foreground: ${e.message ?: e}", e)
        }
    }
}

/** A successful Android establish replaces any previous interface before the FD is detached. */
internal fun <T : Closeable> openTunnelFd(
    wasActive: Boolean,
    establish: () -> T,
    promote: () -> Unit,
    detach: (T) -> Int,
    onFailure: (Exception, Boolean) -> Unit,
): Int? {
    var established = false
    return try {
        establish().use { tunnel ->
            established = true
            // Keep ownership of the descriptor until foreground promotion succeeds.
            promote()
            detach(tunnel)
        }
    } catch (e: Exception) {
        onFailure(e, !wasActive || established)
        null
    }
}
