package org.vcibridge.android

/**
 * The Rust core (libvcibridge.so): the J2534 engine and the shared adapter
 * backend. JNI glue: src/android.rs. Status codes are J2534 (0 = no error).
 * Calls that talk to the adapter block; make them off the main thread.
 */
object VciCore {
    init {
        System.loadLibrary("vcibridge")
    }

    /** Receives the vehicle suite's output, one line per call. */
    fun interface LineSink {
        fun line(s: String)
    }

    /** Driver trace file; call once, before anything else. */
    @JvmStatic external fun setLogFile(path: String, rpcTrace: Boolean)

    /** Profile (`ap200`, `ap2500`, `topscan`) for a Bluetooth name, or null if unsupported. */
    @JvmStatic external fun profileForName(btName: String): String?

    @JvmStatic external fun profileDescription(profile: String): String

    /** Install the adapter over one end of a socketpair; takes ownership of [fd]. */
    @JvmStatic external fun attach(fd: Int, profile: String): Int

    /** Close and remove the adapter. */
    @JvmStatic external fun detach()

    /** PassThruOpen: handshake and ReadVersion. */
    @JvmStatic external fun open(): Int

    /** PassThruClose for one open. */
    @JvmStatic external fun close(): Int

    @JvmStatic external fun firmware(): String

    /** Battery voltage in mV, or a negative J2534 status. */
    @JvmStatic external fun readVbattMv(): Int

    /** Latest cached battery voltage in mV (0 if none), lock-free during active sessions. */
    @JvmStatic external fun cachedVbattMv(): Int

    @JvmStatic external fun lastError(): String

    /** The shared vehicle suite (src/suite.rs). Blocks about 30 s. */
    @JvmStatic external fun runSuite(sink: LineSink): Int

    /** Serve a pass-thru session on [fd] (takes ownership); 0 or ERR_DEVICE_IN_USE. */
    @JvmStatic external fun serveSession(fd: Int, client: String, packageName: String): Int

    /** Serve a pass-thru session resolving persona from [autoMatch] and optional [manualPersona]. */
    @JvmStatic external fun serveSessionWithPersona(
        fd: Int,
        client: String,
        packageName: String,
        autoMatch: Boolean,
        manualPersona: String?,
    ): Int

    /** Built-in personas, one `id\tlabel` line per entry. */
    @JvmStatic external fun availablePersonas(): String

    /** Active persona ID (e.g. `standard-j2534-2`). */
    @JvmStatic external fun activePersona(): String

    /** Live J2534 protocol IDs supported by the currently attached adapter. */
    @JvmStatic external fun supportedProtocols(): IntArray

    /** The app using the active pass-thru session, or null. */
    @JvmStatic external fun sessionClient(): String?

    /** The package name of the app using the active pass-thru session, or null. */
    @JvmStatic external fun sessionPackage(): String?

    /** Force-drop the active pass-thru session and wait briefly for cleanup. */
    @JvmStatic external fun dropActiveSession(): Boolean

    /** Pass criteria for suite output: one `name\t1|0` line per check. */
    @JvmStatic external fun suiteChecks(output: String): String
}
