// SPDX-License-Identifier: Apache-2.0
package org.vcibridge.passthru

/**
 * Names and codes of the Android pass-thru spec, version 1 (DRAFT: the
 * `org.vcibridge.passthru` namespace is a placeholder until the spec is
 * published). Protocol: android/spec/PROTOCOL.md.
 */
object PassThru {
    const val SPEC_VERSION = 1

    /** Intent action of an implementer's bound service. */
    const val ACTION_SERVICE = "org.vcibridge.passthru.action.PASSTHRU_SERVICE"

    /** `<meta-data>` on the service: an XML resource describing the implementer. */
    const val META_DATA = "org.vcibridge.passthru"

    // getInfo()
    const val KEY_SPEC_VERSION = "specVersion"
    const val KEY_IMPLEMENTER = "implementer"
    const val KEY_DEVICE_CONNECTED = "deviceConnected"
    const val KEY_DEVICE_NAME = "deviceName"
    const val KEY_FIRMWARE = "firmware"
    const val KEY_ACTIVE_CLIENT = "activeClient"
    /** Optional live J2534 protocol IDs (`IntArray`) supported by the currently connected adapter. */
    const val KEY_PROTOCOLS = "protocols"
    /** Optional connected adapter kind/profile ID (e.g. `ap200`, `ap2500`, `topscan`). */
    const val KEY_ADAPTER_PROFILE = "adapterProfile"
    /** Optional active presentation persona ID (e.g. `standard-j2534-2`). */
    const val KEY_ACTIVE_PERSONA = "activePersona"

    // openSession(client, ...)
    const val KEY_CLIENT_NAME = "clientName"

    // openSession(..., result)
    const val KEY_STATUS = "status"
    const val KEY_MESSAGE = "message"
    const val KEY_RESOLUTION = "resolution"

    // Status codes: J2534 where one fits, spec codes above 0x10000.
    const val STATUS_OK = 0x00
    const val ERR_FAILED = 0x07
    const val ERR_DEVICE_NOT_CONNECTED = 0x08
    const val ERR_DEVICE_IN_USE = 0x0E
    /** The user hasn't allowed this app yet; launch KEY_RESOLUTION, then retry. */
    const val STATUS_CONSENT_REQUIRED = 0x10100
    /** The client speaks a spec version the implementer doesn't. */
    const val STATUS_VERSION_MISMATCH = 0x10101
}
