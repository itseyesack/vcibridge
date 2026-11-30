package org.vcibridge.android

import android.annotation.SuppressLint
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothSocket
import android.os.ParcelFileDescriptor
import android.system.Os
import android.system.OsConstants
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread

/**
 * The Bluetooth transport. It only moves bytes (AGENTS.md hard rule 6):
 * an SPP RFCOMM socket on one side, one end of a socketpair on the other,
 * whose far end belongs to the Rust core ([VciCore.attach]). Keepalive and
 * timeouts are the core's job.
 */
class BtLink(
    private val adapter: BluetoothAdapter,
    private val device: BluetoothDevice,
    private val profile: String,
    private val onLost: (BtLink) -> Unit,
) {
    private var socket: BluetoothSocket? = null
    private var ours: ParcelFileDescriptor? = null
    private var attached = false
    private val closing = AtomicBoolean(false)
    private val lostReported = AtomicBoolean(false)

    /** Connect RFCOMM and attach the core. Blocks; retries once on cold-boot/swap hiccups. */
    @SuppressLint("MissingPermission")
    @Throws(IOException::class)
    fun connect() {
        var lastErr: IOException? = null
        var connectedSocket: BluetoothSocket? = null
        for (attempt in 1..2) {
            adapter.cancelDiscovery() // discovery slows connects down
            // Public Android Bluetooth SPP API (no hidden APIs or root required).
            val s = device.createInsecureRfcommSocketToServiceRecord(SPP_UUID)
            socket = s
            try {
                s.connect()
                connectedSocket = s
                break
            } catch (e: IOException) {
                lastErr = e
                runCatching { s.close() }
                socket = null
                if (attempt < 2 && !closing.get()) {
                    try {
                        Thread.sleep(650)
                    } catch (_: InterruptedException) {
                        break
                    }
                }
            }
        }
        val s = connectedSocket ?: throw (lastErr ?: IOException("RFCOMM connect failed"))
        val (mine, theirs) = ParcelFileDescriptor.createSocketPair()
        ours = mine
        val rc = VciCore.attach(theirs.detachFd(), profile)
        if (rc != 0) throw IOException("attach failed: ${VciCore.lastError()}")
        attached = true
        pump("bt-rx", s.inputStream, FileOutputStream(mine.fileDescriptor))
        pump("bt-tx", FileInputStream(mine.fileDescriptor), s.outputStream)
    }

    private fun pump(name: String, input: InputStream, output: OutputStream) =
        thread(name = "vcibridge-$name", isDaemon = true) {
            val buf = ByteArray(4096)
            try {
                while (true) {
                    val n = input.read(buf)
                    if (n < 0) break
                    output.write(buf, 0, n)
                    output.flush()
                }
            } catch (_: IOException) {
            }
            if (!closing.get() && lostReported.compareAndSet(false, true)) onLost(this)
        }

    /** Tear down: EOF to the core and both pumps, then the socket and the core. */
    fun close() {
        if (!closing.compareAndSet(false, true)) return
        // shutdown wakes readers blocked on the socketpair; close alone doesn't.
        ours?.let { runCatching { Os.shutdown(it.fileDescriptor, OsConstants.SHUT_RDWR) } }
        runCatching { socket?.close() }
        if (attached) VciCore.detach()
        runCatching { ours?.close() }
    }

    companion object {
        val SPP_UUID: UUID = UUID.fromString("00001101-0000-1000-8000-00805F9B34FB")
    }
}
