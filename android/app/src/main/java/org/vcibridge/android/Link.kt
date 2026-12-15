package org.vcibridge.android

import android.annotation.SuppressLint
import android.bluetooth.BluetoothManager
import android.content.Context
import android.util.Log
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import java.io.IOException
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/** A Bluetooth device in the picker. [profile] is null if it isn't a supported adapter. */
data class Dev(val name: String, val address: String, val profile: String?, val bonded: Boolean)

enum class Phase { Idle, Connecting, Connected, Failed }

data class LinkUi(
    val phase: Phase = Phase.Idle,
    val dev: Dev? = null,
    val firmware: String? = null,
    val vbattMv: Int? = null,
    val error: String? = null,
)

data class SuiteUi(
    val running: Boolean = false,
    val lines: List<String> = emptyList(),
    val checks: List<Pair<String, Boolean>> = emptyList(),
    val exit: Int? = null,
)

/**
 * The connection manager: one adapter link for the whole app. The UI and
 * [LinkService] observe its state; the service keeps the process alive
 * while a link is up.
 */
object Link {
    private const val TAG = "VCIBridge"
    private const val PREFS = "vci_link"
    private const val KEY_LAST_ADDR = "last_address"
    private const val KEY_LAST_NAME = "last_name"
    private const val KEY_LAST_PROFILE = "last_profile"
    private const val VBATT_POLL_MS = 2_000L

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val lock = Mutex()
    private var bt: BtLink? = null
    private var opened = false
    private var poll: Job? = null

    private val _ui = MutableStateFlow(LinkUi())
    val ui: StateFlow<LinkUi> = _ui.asStateFlow()
    private val _suite = MutableStateFlow(SuiteUi())
    val suite: StateFlow<SuiteUi> = _suite.asStateFlow()
    private val _session = MutableStateFlow<String?>(null)
    /** The app holding the pass-thru session, if any. */
    val session: StateFlow<String?> = _session.asStateFlow()
    private val _events = MutableStateFlow<List<String>>(emptyList())
    val events: StateFlow<List<String>> = _events.asStateFlow()

    private val clock = SimpleDateFormat("HH:mm:ss", Locale.US)

    fun log(msg: String) {
        Log.i(TAG, msg)
        val line = "${clock.format(Date())}  $msg"
        _events.update { (it + line).takeLast(500) }
    }

    fun clearLog() = _events.update { emptyList() }

    fun connect(ctx: Context, dev: Dev) {
        val app = ctx.applicationContext
        val profile = dev.profile ?: return
        LinkService.start(app)
        scope.launch {
            lock.withLock {
                teardownLocked()
                connectLocked(app, dev, profile)
            }
        }
    }

    fun disconnect(ctx: Context) {
        val app = ctx.applicationContext
        scope.launch {
            lock.withLock {
                if (bt != null) log("Disconnected")
                teardownLocked()
                _ui.value = LinkUi()
            }
            LinkService.stop(app)
        }
    }

    /**
     * Last-used adapter (if still bonded) or the sole bonded supported VCI on the phone,
     * allowing [PassThruService] to connect automatically without opening VCI Bridge UI.
     */
    @SuppressLint("MissingPermission")
    fun preferredAutoAdapter(ctx: Context): Dev? {
        val app = ctx.applicationContext
        val prefs = app.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val savedAddr = prefs.getString(KEY_LAST_ADDR, null)
        val savedName = prefs.getString(KEY_LAST_NAME, null)
        val savedProfile = prefs.getString(KEY_LAST_PROFILE, null)

        val bonded = runCatching {
            app.getSystemService(BluetoothManager::class.java)?.adapter?.bondedDevices.orEmpty()
        }.getOrDefault(emptySet())

        if (!savedAddr.isNullOrBlank() && !savedProfile.isNullOrBlank()) {
            val match = bonded.firstOrNull { it.address.equals(savedAddr, ignoreCase = true) }
            if (match != null) {
                val nm = runCatching { match.name }.getOrNull() ?: savedName ?: savedAddr
                val prof = VciCore.profileForName(nm) ?: savedProfile
                return Dev(nm, match.address, prof, bonded = true)
            }
        }

        val supported = bonded.mapNotNull { d ->
            val nm = runCatching { d.name }.getOrNull() ?: return@mapNotNull null
            val prof = VciCore.profileForName(nm) ?: return@mapNotNull null
            Dev(nm, d.address, prof, bonded = true)
        }
        return supported.singleOrNull()
    }

    /**
     * Ensure the adapter link is connected (and still responsive after moving between vehicles)
     * on the calling Binder worker thread before opening a pass-thru session.
     */
    fun ensureConnectedBlocking(ctx: Context): Pair<Boolean, String?> = runBlocking(Dispatchers.IO) {
        val app = ctx.applicationContext
        lock.withLock {
            if (_ui.value.phase == Phase.Connected) {
                // When idle (no session active), verify the link hasn't gone stale after an OBD unplug/swap.
                if (VciCore.sessionClient() == null) {
                    val mv = VciCore.readVbattMv()
                    if (mv >= 0) {
                        return@withLock true to null
                    }
                    log("Adapter health probe failed after vehicle swap; reconnecting")
                    teardownLocked()
                } else {
                    return@withLock true to null
                }
            }
            val dev = _ui.value.dev?.takeIf { it.profile != null } ?: preferredAutoAdapter(app)
                ?: return@withLock false to null
            val profile = dev.profile ?: return@withLock false to null
            LinkService.start(app)
            teardownLocked()
            connectLocked(app, dev, profile)
            val state = _ui.value
            (state.phase == Phase.Connected) to state.error
        }
    }

    private fun saveLastAdapter(app: Context, dev: Dev, profile: String) {
        app.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_LAST_ADDR, dev.address)
            .putString(KEY_LAST_NAME, dev.name)
            .putString(KEY_LAST_PROFILE, profile)
            .apply()
    }

    private fun connectLocked(app: Context, dev: Dev, profile: String) {
        _ui.value = LinkUi(Phase.Connecting, dev)
        log("Connecting to ${dev.name} (${dev.address}), profile $profile")
        val adapter = app.getSystemService(BluetoothManager::class.java)?.adapter
        if (adapter == null || !adapter.isEnabled) {
            fail(app, "Bluetooth is off")
            return
        }
        val link = BtLink(adapter, adapter.getRemoteDevice(dev.address), profile, ::onLost)
        try {
            link.connect()
        } catch (e: IOException) {
            link.close()
            log("RFCOMM connect failed: ${e.message}")
            fail(
                app,
                "The adapter didn't answer over Bluetooth. Is it plugged into the car, and " +
                    "disconnected from other apps (it takes one connection at a time)?",
            )
            return
        } catch (e: SecurityException) {
            link.close()
            fail(app, "Bluetooth permission missing")
            return
        }
        bt = link
        log("RFCOMM up; opening the adapter")
        val rc = VciCore.open()
        if (rc != 0) {
            val err = VciCore.lastError()
            teardownLocked()
            fail(app, "Adapter didn't answer (status 0x%02X) %s".format(rc, err).trim())
            return
        }
        opened = true
        saveLastAdapter(app, dev, profile)
        val fw = VciCore.firmware()
        val mv = VciCore.readVbattMv()
        _ui.value = LinkUi(Phase.Connected, dev, fw, mv.takeIf { it >= 0 })
        log("Connected: firmware $fw, battery ${volts(mv)}")
        poll = scope.launch {
            var tick = 0L
            while (isActive) {
                delay(1_000)
                refreshSession()
                if (_session.value != null) {
                    // During an active client session, pick up any fresh VBATT
                    // observed by the engine lock-free without adding BT traffic.
                    val cached = VciCore.cachedVbattMv()
                    if (cached > 0) {
                        _ui.update { if (it.phase == Phase.Connected) it.copy(vbattMv = cached) else it }
                    }
                    continue
                }
                if (++tick % (VBATT_POLL_MS / 1_000) != 0L || _suite.value.running) continue
                val v = VciCore.readVbattMv()
                _ui.update { if (it.phase == Phase.Connected) it.copy(vbattMv = v.takeIf { v >= 0 }) else it }
            }
        }
    }

    fun refreshSession() {
        val now = VciCore.sessionClient()
        val before = _session.value
        if (now != before) {
            _session.value = now
            if (now == null && before != null) log("Session ended ($before)")
        }
    }

    private fun onLost(link: BtLink) {
        scope.launch {
            lock.withLock {
                if (bt !== link) return@withLock
                teardownLocked()
                _ui.update { it.copy(phase = Phase.Failed, error = "Bluetooth link lost") }
                log("Bluetooth link lost")
            }
        }
    }

    private fun fail(app: Context, msg: String) {
        _ui.update { it.copy(phase = Phase.Failed, error = msg) }
        log(msg)
        LinkService.stop(app)
    }

    private fun teardownLocked() {
        poll?.cancel()
        poll = null
        if (opened) {
            VciCore.close()
            opened = false
        }
        bt?.close()
        bt = null
    }

    /** Run the shared vehicle suite on the connected adapter. */
    fun runSuite() {
        if (_suite.value.running || _ui.value.phase != Phase.Connected) return
        _suite.value = SuiteUi(running = true)
        log("Vehicle test started")
        scope.launch {
            val rc = VciCore.runSuite { line -> _suite.update { it.copy(lines = it.lines + line) } }
            val output = _suite.value.lines.joinToString("\n")
            val checks = VciCore.suiteChecks(output).lines().filter { it.isNotBlank() }.map {
                val (name, ok) = it.split('\t')
                name to (ok == "1")
            }
            _suite.update { it.copy(running = false, exit = rc, checks = checks) }
            log("Vehicle test finished: exit $rc, ${checks.count { it.second }}/${checks.size} checks passed")
        }
    }

    /** Profile description without the backend jargon, for the UI. */
    fun profileLabel(profile: String): String =
        VciCore.profileDescription(profile).replace(" J2534-RPC backend", "").ifEmpty { profile }

    fun volts(mv: Int?): String =
        if (mv == null || mv < 0) "n/a" else "%.2f V".format(Locale.US, mv / 1000.0)
}
