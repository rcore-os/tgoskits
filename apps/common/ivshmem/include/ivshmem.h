/* SPDX-License-Identifier: Apache-2.0 */

#ifndef IVSHMEM_H_
#define IVSHMEM_H_

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Maximum payload carried by one IVSHMEM record. */
#define IVSHMEM_MAX_RECORD_BYTES 48U

/* Largest accepted timeout_ms value. */
#define IVSHMEM_MAX_TIMEOUT_MS 60000

/* Opaque connection handle for one IVSHMEM session. */
struct ivshmem;

/*
 * Caller memory contract:
 *
 * out points to a writable slot for one struct ivshmem pointer. data addresses len
 * readable bytes and send leaves those bytes unchanged. buffer addresses cap
 * writable bytes, and recv has exclusive access to that region for the
 * duration of the call. All of these pointer slots and memory regions must
 * remain valid during the call and must not overlap a live opaque handle.
 */

/*
 * Open the application's provisioned IVSHMEM endpoint.
 *
 * This compatibility entry point selects the sole peer in a two-peer profile.
 * A profile that exposes multiple logical peers returns -EDESTADDRREQ; use
 * ivshmem_open_peer() for those profiles. A device implementation that supports
 * only one session may return -EBUSY while another session is active. Open
 * does not wait for the peer; send and receive establish the session within
 * their own timeout.
 *
 * All calls on a live connection, including close, must be serialized by the
 * caller. Functions are not reentrant on the same connection.
 *
 * @param out Receives the opaque handle on success and is set to NULL on
 *            failure. A NULL out returns -EINVAL.
 * @return 0 on success, or a negative errno value on failure.
 */
int ivshmem_open(struct ivshmem **out);

/*
 * Open one logical peer lane.
 *
 * peer_id is an addressable slot index in the provisioned profile, not a
 * per-handle ordinal. The local slot and IDs outside the profile return
 * -EINVAL. A profile without peer-addressable lanes returns -EOPNOTSUPP, and
 * an already-open lane returns -EBUSY. The peer need not be online; send and
 * receive establish the session within their own timeout.
 *
 * out follows the same NULL and failure-clearing contract as ivshmem_open().
 *
 * @return 0 on success, or a negative errno value on failure.
 */
int ivshmem_open_peer(uint16_t peer_id, struct ivshmem **out);

/*
 * List the logical peer slots addressable from this endpoint.
 *
 * The return value is the total number of logical slots excluding the local
 * slot. Slots may be offline and are still counted. If peers is NULL and cap
 * is zero, the call only queries the count and succeeds. A NULL peers pointer
 * with nonzero cap returns -EINVAL. When cap is smaller than the total count,
 * the call returns -ENOSPC and does not write the array.
 *
 * @param peers Receives peer IDs when non-NULL.
 * @param cap   Number of uint16_t entries available in peers.
 * @return the total logical peer count on success, or a negative errno value.
 */
int ivshmem_list_peers(uint16_t *peers, size_t cap);

/*
 * Send one complete record.
 *
 * Exactly one record of 1..IVSHMEM_MAX_RECORD_BYTES bytes is published on
 * success. A NULL connection, NULL data pointer, or zero length returns
 * -EINVAL; len greater than IVSHMEM_MAX_RECORD_BYTES returns -EMSGSIZE.
 *
 * timeout_ms == 0 makes one nonblocking attempt. timeout_ms in
 * 1..IVSHMEM_MAX_TIMEOUT_MS bounds the operation, including any required peer
 * handshake. Values below zero or above IVSHMEM_MAX_TIMEOUT_MS return -EINVAL.
 *
 * @return 0 on success, -EAGAIN when the session or ring capacity remains
 *         unavailable through the timeout, -EPIPE after a confirmed session
 *         reset, or another negative errno value.
 *
 * -EAGAIN means the record was not published. Other failures, including a
 * confirmed session loss, may race with the peer receiving a record; callers
 * must handle them according to the session semantics. After -EPIPE,
 * subsequent operations on this handle return -EPIPE until it is closed and
 * the connection is reopened.
 */
int ivshmem_send(struct ivshmem *connection, const void *data, size_t len,
             int32_t timeout_ms);

/*
 * Receive one complete record.
 *
 * connection and buffer must be non-NULL, and cap must be greater than zero;
 * otherwise the call returns -EINVAL. cap may exceed IVSHMEM_MAX_RECORD_BYTES. On
 * success the return value is the record length, in the range
 * 1..IVSHMEM_MAX_RECORD_BYTES.
 *
 * If the next legal record does not fit cap, the call returns -ENOSPC and that
 * record remains pending unchanged for a later call.
 *
 * The common interface only emits records of 1..IVSHMEM_MAX_RECORD_BYTES.
 * Zero-length or oversized records exposed by another low-level interface are
 * protocol-incompatible. A backend may report -EMSGSIZE, or it may close the
 * session and surface -EPIPE. The disposition of such a record is not
 * guaranteed to preserve it for a later call.
 *
 * timeout_ms == 0 makes one nonblocking attempt. timeout_ms in
 * 1..IVSHMEM_MAX_TIMEOUT_MS bounds the operation, including any required peer
 * handshake. Values below zero or above IVSHMEM_MAX_TIMEOUT_MS return -EINVAL.
 * Session handshake progress may have occurred when the timeout expires.
 *
 * @return the positive record length on success, -EAGAIN when no legal record
 *         is available through the timeout, -EPIPE after a confirmed session
 *         reset, or another negative errno value.
 *
 * After -EPIPE, subsequent operations on this handle return -EPIPE until it is
 * closed and the connection is reopened.
 */
int ivshmem_recv(struct ivshmem *connection, void *buffer, size_t cap,
             int32_t timeout_ms);

/*
 * Shared-payload callbacks.
 *
 * bytes addresses exactly len bytes for the duration of the callback. It is
 * valid only inside that invocation and must not be retained. The callback is
 * synchronous, runs on the calling thread, and must not reenter any IVSHMEM call
 * on the same connection, including close. A write callback must initialize
 * every byte in its range; a read callback may read every byte in its range.
 *
 * The implementation invokes these callbacks on the negotiated shared bytes
 * and does not allocate or copy a payload buffer. A zero-copy data path is
 * therefore available only when fill generates bytes in place or consume
 * processes them in place.
 */
typedef void (*ivshmem_shared_write_fn)(void *bytes, size_t len, void *context);
typedef void (*ivshmem_shared_read_fn)(const void *bytes, size_t len, void *context);

/*
 * Publish one descriptor-backed payload in the connection's shared window.
 *
 * Shared payloads are opt-in and negotiated per peer session. Both peers must
 * request the payload-descriptor feature; otherwise the call returns
 * -EOPNOTSUPP. Negotiation is invalidated when the session incarnation
 * changes. A NULL connection or fill callback returns -EINVAL.
 *
 * offset is relative to the session-granted writable payload window and is not
 * a virtual, physical, BAR, or guest-physical address. No address-based map is
 * exposed. offset + len must lie entirely inside that common window and len
 * must be nonzero; otherwise the call returns -EINVAL.
 *
 * The call first waits for peer-session sender credit. Credit is recovered
 * only when the peer acknowledges the previous outgoing payload. If handshake
 * or credit is unavailable through timeout_ms, the call returns -EAGAIN
 * without invoking fill or committing a descriptor. timeout_ms == 0 makes one
 * nonblocking attempt. Values below zero or above IVSHMEM_MAX_TIMEOUT_MS return
 * -EINVAL. The timeout includes handshake and credit polling but excludes work
 * performed by fill.
 *
 * Once credit is available, fill is invoked with exactly len writable shared
 * bytes. fill must initialize all of them before returning. The returned 0
 * means the descriptor has been committed; it does not mean that the peer has
 * consumed or acknowledged this payload. The next write waits for that
 * acknowledgement as its credit.
 *
 * Calls on one connection must be serialized, and fill must not reenter this
 * or any other operation on the same handle. A failure after commit may leave
 * peer visibility uncertain. Callers must follow the published error and
 * session semantics and must not retry blindly.
 *
 * @param connection Live connection from ivshmem_open() or ivshmem_open_peer().
 * @param offset     Offset in the negotiated writable payload window.
 * @param len        Nonzero payload length in bytes.
 * @param timeout_ms Handshake and credit timeout.
 * @param fill       In-place payload writer, called only after credit.
 * @param context    Opaque pointer passed to fill unchanged.
 * @return 0 after commit, -EAGAIN without credit through the timeout,
 *         -EOPNOTSUPP when not negotiated, -EPIPE after a confirmed session
 *         reset, or another negative errno value.
 */
int ivshmem_write_shared(struct ivshmem *connection, uint32_t offset, uint32_t len,
                     int32_t timeout_ms, ivshmem_shared_write_fn fill,
                     void *context);

/*
 * Receive and consume one descriptor-backed shared payload.
 *
 * Shared payloads are opt-in and negotiated per peer session. Both peers must
 * request the payload-descriptor feature; otherwise the call returns
 * -EOPNOTSUPP. Negotiation is invalidated when the session incarnation
 * changes. The incoming descriptor range is validated against the
 * session-granted payload window; no address-based map is exposed to the
 * application. A NULL connection or consume callback returns -EINVAL.
 *
 * The call waits for a descriptor. If none is available through timeout_ms, it
 * returns -EAGAIN without invoking consume or acknowledging a payload.
 * timeout_ms == 0 makes one nonblocking attempt. Values below zero or above
 * IVSHMEM_MAX_TIMEOUT_MS return -EINVAL. The timeout includes handshake and polling
 * but excludes work performed by consume.
 *
 * consume receives exactly the committed payload length as readable shared
 * bytes. The sender must have initialized every byte, and the bytes pointer is
 * valid only until consume returns. consume must not retain the pointer or
 * reenter any IVSHMEM call on the same connection, including close. Calls on one
 * connection must be serialized.
 *
 * A return of 0 means consume has returned and the received descriptor has
 * been acknowledged successfully. If acknowledgement fails after consume
 * returns, the call reports the error even though consume may already have
 * completed caller-visible side effects. Such an outcome is uncertain with
 * respect to acknowledgement; callers must follow the published error and
 * session semantics and must not assume the payload remains pending.
 *
 * @param connection Live connection from ivshmem_open() or ivshmem_open_peer().
 * @param timeout_ms Handshake and descriptor-polling timeout.
 * @param consume    In-place payload reader, called before acknowledgement.
 * @param context    Opaque pointer passed to consume unchanged.
 * @return 0 after consume and acknowledgement, -EAGAIN when no descriptor is
 *         available through the timeout, -EOPNOTSUPP when not negotiated,
 *         -EPIPE after a confirmed session reset, or another negative errno
 *         value.
 */
int ivshmem_read_shared(struct ivshmem *connection, int32_t timeout_ms,
                    ivshmem_shared_read_fn consume, void *context);

/*
 * Select whether this connection notifies its peer through the endpoint.
 *
 * Every connection starts with notifications enabled, which is the behaviour
 * existing applications rely on: an operation that publishes progress writes
 * the peer doorbell, and the receiving side consumes the endpoint event status
 * before it looks at the shared rings. Passing zero stops later send, receive,
 * shared payload, and close operations on this connection from writing the
 * peer doorbell. Send, receive, and shared-payload operations are guaranteed
 * not to read or clear endpoint event status registers on polling profiles,
 * such as message-lane profiles, or when waiting for peer progress with
 * timeout_ms == 0. On an interrupt-driven two-peer profile, a call with
 * timeout_ms > 0 can still wait for and clear an endpoint event after
 * notifications are disabled. The records still travel through the same
 * shared memory rings; the shared-memory protocol is unchanged.
 *
 * With notifications disabled the caller owns peer progress. The remote end
 * must be able to observe the shared rings without being woken, so both ends
 * run silent and every wait is caller-driven: each operation uses
 * timeout_ms == 0 and the application polls the shared rings itself. A peer
 * close and a session reset remain visible in the shared session state, so
 * neither needs a doorbell to be observed. Leaving only one end silent stalls
 * the other, because a peer waiting for an interrupt that is never delivered
 * makes no progress.
 *
 * Opening a connection still notifies: the session that open publishes is
 * announced through the endpoint. The switch therefore takes effect from the
 * first call that follows it, and it may be changed again at any time.
 *
 * Close is not covered by the silent-transfer register guarantee. Endpoint
 * teardown may still access endpoint registers: on Zephyr, opening a connection
 * enables endpoint interrupts, and closing the last session disables them and
 * resets endpoint event status even when the final session was switched
 * silent.
 *
 * @param connection Live connection from ivshmem_open() or ivshmem_open_peer().
 * @param enabled    Zero disables peer doorbells for this connection; any
 *                   other value enables them.
 * @return 0 on success, -EINVAL for a NULL connection, or -EOPNOTSUPP when the
 *         backend cannot switch its notification path.
 */
int ivshmem_set_notify(struct ivshmem *connection, int enabled);

/*
 * Close a live connection.
 *
 * The caller must ensure that no other call is in progress. close consumes the
 * handle on every return path, including errors: after close returns, the
 * handle is invalid and must not be retried or used again. A NULL handle
 * returns -EINVAL.
 *
 * @return 0 on success, or a negative errno value if cleanup reported an error.
 */
int ivshmem_close(struct ivshmem *connection);

#ifdef __cplusplus
}
#endif

#endif /* IVSHMEM_H_ */
