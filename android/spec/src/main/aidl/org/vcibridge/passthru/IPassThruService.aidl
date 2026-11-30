// SPDX-License-Identifier: Apache-2.0
package org.vcibridge.passthru;

import android.os.Bundle;
import android.os.ParcelFileDescriptor;

/**
 * A pass-thru implementer's bound service (intent action
 * PassThru.ACTION_SERVICE). Keys and status codes: PassThru.kt.
 * Everything after openSession travels over the returned socket
 * (PROTOCOL.md).
 */
interface IPassThruService {
    /** Spec version, implementer, device and session state. */
    Bundle getInfo();

    /**
     * Open a session for the calling app. Returns one end of a stream
     * socketpair, or null with KEY_STATUS, KEY_MESSAGE and, when the user can
     * fix it (consent, connect an adapter), a KEY_RESOLUTION PendingIntent
     * in result.
     */
    ParcelFileDescriptor openSession(in Bundle client, out Bundle result);
}
