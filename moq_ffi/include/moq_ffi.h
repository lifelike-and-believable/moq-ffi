/*
 * MoQ FFI - C API for Media over QUIC Transport
 * 
 * This header provides a C interface to the Rust moq-transport library.
 * It enables C++ applications (including Unreal Engine plugins) to use
 * the MoQ protocol for low-latency media streaming.
 */

#ifndef MOQ_FFI_H
#define MOQ_FFI_H

#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ───────────────────────────────────────────────
 * Platform-specific exports
 * ─────────────────────────────────────────────── */
#if defined(_WIN32) || defined(_WIN64)
    #ifdef MOQ_FFI_EXPORTS
        #define MOQ_API __declspec(dllexport)
    #else
        #define MOQ_API __declspec(dllimport)
    #endif
#else
    #define MOQ_API __attribute__((visibility("default")))
#endif

/* ───────────────────────────────────────────────
 * Types
 * ─────────────────────────────────────────────── */

/**
 * Opaque handle to a MoQ client session
 */
typedef struct MoqClient MoqClient;

/**
 * Opaque handle to a MoQ publisher
 */
typedef struct MoqPublisher MoqPublisher;

/**
 * Opaque handle to a MoQ subscriber
 */
typedef struct MoqSubscriber MoqSubscriber;

/**
 * Result code for MoQ operations
 */
typedef enum {
    MOQ_OK = 0,
    MOQ_ERROR_INVALID_ARGUMENT = 1,
    MOQ_ERROR_CONNECTION_FAILED = 2,
    MOQ_ERROR_NOT_CONNECTED = 3,
    MOQ_ERROR_TIMEOUT = 4,
    MOQ_ERROR_INTERNAL = 5,
    MOQ_ERROR_UNSUPPORTED = 6,
    MOQ_ERROR_BUFFER_TOO_SMALL = 7,
    /** moq_publish_data only: the connection is behind; the payload was not taken */
    MOQ_ERROR_BACKLOGGED = 8,
} MoqResultCode;

/**
 * Result structure
 */
typedef struct {
    MoqResultCode code;
    const char* message;  // Owned by FFI layer, free with moq_free_str()
} MoqResult;

/**
 * Connection state callback
 */
typedef enum {
    MOQ_STATE_DISCONNECTED = 0,
    MOQ_STATE_CONNECTING = 1,
    MOQ_STATE_CONNECTED = 2,
    MOQ_STATE_FAILED = 3,
} MoqConnectionState;

/**
 * Delivery mode for data transmission
 *
 * What a subscriber can rely on, in both modes: each payload is delivered
 * at most once and, when delivered, whole and byte-exact (a payload whose
 * stream was cut off is dropped, not delivered truncated). Publish order
 * only as described for stream mode below. If order matters across all
 * payloads, put a sequence number or timestamp in the payload.
 *
 * Size: a subscriber delivers payloads of up to 16 MiB (16,777,216 bytes).
 * A larger one is dropped with a warning in the log and the subscription
 * goes on; the publisher is not told. moq_publish_data() does not check the
 * size, so keep payloads below this limit. The size a payload announces on
 * the wire is not trusted: the subscriber reserves at most 64 KiB before
 * the bytes arrive.
 *
 * MOQ_DELIVERY_STREAM (draft 18): successive payloads are the objects of a
 *   MoQ group, and each group is sent on one QUIC stream at each hop. A group
 *   starts with a payload, takes the payloads published in the next 20 ms,
 *   and then ends, also when nothing more is published. Each payload is
 *   retransmitted until it arrives.
 *   - Order: payloads of one group arrive in publish order. Across groups
 *     order is not guaranteed (separate streams), so two payloads published
 *     either side of a group's end can arrive swapped.
 *   - Loss holds data up: a lost packet holds up the rest of its group by
 *     about one round trip, and the groups after it too, because the
 *     subscriber hands groups on one after another.
 *   - Bursts: a burst published back to back is one group, so it arrives
 *     whole even as the first data of a subscription. With one group per
 *     payload (v0.2.0) such a burst was cut to its newest 8 payloads: a relay
 *     creates a track's reader when the track's first stream arrives, and
 *     until it has picked that reader up moq-transport 0.17.1 keeps only the
 *     newest 8 groups (MAX_UNCLAIMED_HISTORY), dropping the older ones without
 *     any error at the publisher. Seen on moq-relay-ietf and on Cloudflare's
 *     relay.
 *   - A payload can still be lost: when more than 8 groups (160 ms or more of
 *     publishing) reach a relay in one go before it has picked the track up,
 *     for example after the network held them back; when a publisher, the
 *     relay or the subscriber falls 1024 groups (about 20 s) behind
 *     (moq-transport ends that reader, and the draft-18 build then subscribes
 *     again); with the rest of its group when that group's stream is reset;
 *     and when the subscription is not active.
 *   Draft 07 and Draft 14 builds: every payload is a group of its own, on its
 *   own stream; payloads are not ordered, and the burst behaviour above was
 *   not measured.
 * MOQ_DELIVERY_DATAGRAM: one QUIC datagram per payload (at most 1127 bytes in
 *   the draft-18 build). Not retransmitted, not ordered, and handed on as
 *   "latest only" inside moq-transport (at the publisher, the relay and the
 *   subscriber): a datagram that arrives before the previous one was
 *   handed on replaces it.
 */
typedef enum {
    MOQ_DELIVERY_DATAGRAM = 0,  // Unreliable, unordered, latest-only
    MOQ_DELIVERY_STREAM = 1,    // Retransmitted; ordered within a 20 ms group
} MoqDeliveryMode;

/* ───────────────────────────────────────────────
 * Callbacks
 * ─────────────────────────────────────────────── */

/**
 * Connection state change callback
 * @param user_data User-provided context pointer
 * @param state New connection state
 */
typedef void (*MoqConnectionCallback)(void* user_data, MoqConnectionState state);

/**
 * Data received callback
 * @param user_data User-provided context pointer
 * @param data Pointer to received data buffer
 * @param data_len Length of received data
 */
typedef void (*MoqDataCallback)(void* user_data, const uint8_t* data, size_t data_len);

/**
 * Track announcement callback
 * @param user_data User-provided context pointer
 * @param namespace Namespace of the announced track
 * @param track_name Name of the announced track
 */
typedef void (*MoqTrackCallback)(void* user_data, const char* namespace_str, const char* track_name);

/* ───────────────────────────────────────────────
 * Track Discovery (Catalog-Based)
 * ─────────────────────────────────────────────── */

/**
 * Track information from catalog
 * 
 * Contains metadata about a track discovered via catalog subscription.
 * All string pointers are only valid during the callback invocation.
 */
typedef struct {
    const char* name;           /**< Track name (required, never NULL) */
    const char* codec;          /**< Codec string (may be NULL) */
    const char* mime_type;      /**< MIME type (may be NULL) */
    uint32_t width;             /**< Video width in pixels (0 if not applicable) */
    uint32_t height;            /**< Video height in pixels (0 if not applicable) */
    uint32_t bitrate;           /**< Bitrate in bits per second (0 if unknown) */
    uint32_t sample_rate;       /**< Audio sample rate in Hz (0 if not applicable) */
    const char* language;       /**< Language code, e.g., "en" (may be NULL) */
} MoqTrackInfo;

/**
 * Catalog update callback
 * 
 * Invoked when a catalog track is received with updated track information.
 * 
 * @param user_data User-provided context pointer
 * @param tracks Array of track info structures
 * @param track_count Number of tracks in the array
 * 
 * @note The tracks array and all strings within are only valid during the callback.
 *       Copy any data you need to retain before returning.
 * @note This callback may be invoked from a background thread.
 */
typedef void (*MoqCatalogCallback)(void* user_data, const MoqTrackInfo* tracks, size_t track_count);

/* ───────────────────────────────────────────────
 * Threading and blocking
 * ───────────────────────────────────────────────
 *
 * Every function may be called from any thread. Handles are internally
 * locked; a handle must not be used after its destroy call has started.
 *
 * Calls that never wait for the network or the relay, and may be made from
 * a frame, UI or real-time thread:
 *   moq_init, moq_client_create, moq_announce_namespace,
 *   moq_create_publisher, moq_create_publisher_ex, moq_publisher_destroy,
 *   moq_publish_data, moq_subscribe, moq_subscribe_catalog,
 *   moq_is_connected, moq_is_subscribed,
 *   moq_free_str, moq_version, moq_last_error.
 *   They take short internal locks and start background work. Against a
 *   relay that had stopped answering, each returned in about 0.1 ms or less
 *   (the slowest of 60,000 publishes took 1.3 ms).
 *   moq_publish_data copies the payload and returns: the session sends it
 *   in the background. When the network cannot keep up, it refuses the payload
 *   (MOQ_ERROR_BACKLOGGED) instead of making the caller wait.
 *
 * Calls that can wait for one of your callbacks, and for nothing else:
 *   moq_unsubscribe, moq_subscriber_destroy
 *     wait while that subscriber's data (or catalog) callback is running on
 *     a library thread: at most the duration of one callback invocation.
 *     They do not wait for the relay to acknowledge the unsubscribe.
 *   moq_disconnect, moq_client_destroy, moq_subscribe_announces
 *     wait while a connection or announce callback of that client is
 *     running on another thread: at most the duration of one callback
 *     invocation. Disconnect and destroy do not wait for the connection to
 *     close: the close is sent in the background.
 *     moq_disconnect also invokes the connection callback
 *     (MOQ_STATE_DISCONNECTED) on the calling thread.
 *   Keep callbacks short (hand the work to your own thread or queue) and
 *   these calls are safe on a frame thread too.
 *   Exception: when one of these is called from inside any library callback
 *   it does not wait (two callbacks waiting for each other would never
 *   finish). The callback it concerns is still never invoked again, but an
 *   invocation already running on another thread may still be finishing
 *   when the call returns; do not free what that callback uses until it is
 *   known to have returned, or make the call from your own thread instead.
 *   In particular, moq_disconnect called from inside a callback may run its
 *   MOQ_STATE_DISCONNECTED callback at the same time as another connection
 *   callback of the same client that is executing on another thread.
 *
 * The one call that waits for the network:
 *   moq_connect blocks until the session is established or has failed, at
 *     most 30 seconds. Call it from a background thread. Before reporting
 *     MOQ_STATE_CONNECTING and MOQ_STATE_CONNECTED it also waits for a
 *     connection callback of the same client that is still running on
 *     another thread. A moq_disconnect from another thread (not from inside
 *     a callback) is never followed by a callback of the attempt it ended.
 *
 * Callback threads:
 *   Connection callback: MOQ_STATE_CONNECTING, and MOQ_STATE_CONNECTED or
 *     MOQ_STATE_FAILED for the attempt, on the thread that called
 *     moq_connect; MOQ_STATE_DISCONNECTED from moq_disconnect on the thread
 *     that called it; the end of a session that ended on its own
 *     (MOQ_STATE_FAILED or MOQ_STATE_DISCONNECTED) on a library thread, up
 *     to 0.5 s after the session ended.
 *   Data, catalog and announce callbacks: on library worker threads. The
 *     callbacks of one subscriber never run concurrently; different
 *     subscribers' callbacks may.
 *
 * Inside a callback:
 *   - No internal lock is held while a callback runs. Every function may be
 *     called, on any handle, with these exceptions:
 *   - moq_connect must not be called from a data, catalog or announce
 *     callback, nor from the MOQ_STATE_CONNECTED callback: it returns
 *     MOQ_ERROR_UNSUPPORTED there. The callback for a session that ended on
 *     its own may call moq_connect to reconnect; while it runs,
 *     moq_disconnect and moq_client_destroy from other threads wait for it
 *     (a reconnect inside the callback holds them for up to 30 seconds).
 *   - A connection callback must not destroy the client it is being called
 *     for.
 *   - A data or catalog callback may unsubscribe or destroy its own
 *     subscriber or any other, and may call moq_disconnect.
 *   - After moq_unsubscribe or moq_subscriber_destroy has returned to a
 *     thread that is not inside a library callback, that subscriber's
 *     callback is not running and will not run again. After moq_disconnect
 *     or moq_client_destroy has returned to such a thread, no connection
 *     callback is running, and none will run for the ended session.
 */

/* ───────────────────────────────────────────────
 * Initialization
 * ─────────────────────────────────────────────── */

/**
 * Initialize the MoQ FFI crypto provider
 *
 * Must be called during module initialization before any TLS operations.
 * Safe to call multiple times - subsequent calls are no-ops.
 *
 * This ensures the rustls crypto provider is installed in the process
 * before any TLS connections are attempted.
 *
 * @return true on success (always succeeds)
 * 
 * @note Thread-safe: can be called from any thread
 * @note Idempotent: safe to call multiple times
 * @note Available since: v0.1.0
 * 
 * Example usage:
 * @code
 *   // C++: Call immediately after DLL load / module initialization
 *   moq_init();
 *   
 *   // ... then later ...
 *   // Now safe to create clients and connect
 *   MoqClient* client = moq_client_create();
 * @endcode
 */
MOQ_API bool moq_init(void);

/* ───────────────────────────────────────────────
 * Client Management
 * ─────────────────────────────────────────────── */

/**
 * Create a new MoQ client instance
 * @return Handle to the client or NULL on failure
 */
MOQ_API MoqClient* moq_client_create(void);

/**
 * Destroy a MoQ client and free resources
 * @param client Client handle
 */
MOQ_API void moq_client_destroy(MoqClient* client);

/**
 * Connect to a MoQ relay server
 * 
 * Supported URL schemes:
 * - https:// - WebTransport over QUIC (Draft 07, Draft 14 and Draft 18)
 * 
 * Future enhancements:
 * - quic:// - Raw QUIC connection (planned)
 * 
 * @param client Client handle
 * @param url Connection URL (e.g., "https://relay.example.com:443")
 * @param connection_callback Optional callback for connection state changes
 * @param user_data User context pointer passed to callbacks
 * @return Result of the connection attempt
 * 
 * @note One session per client. On a client that is connected, or on which
 *       another moq_connect() is still running, the call returns
 *       MOQ_ERROR_INTERNAL ("Client is already connected or connecting; call
 *       moq_disconnect first") without invoking the callback or changing
 *       anything. After a failed attempt, or after the session ended, the
 *       same client may connect again.
 * @note moq_disconnect() or moq_client_destroy() from another thread during
 *       an attempt is allowed and cancels it at once: moq_connect() returns
 *       MOQ_ERROR_CONNECTION_FAILED "Connect cancelled by moq_disconnect"
 *       without a further callback (after moq_disconnect(),
 *       MOQ_STATE_DISCONNECTED was the last one), and nothing of the attempt
 *       remains. After moq_disconnect() the client can connect again
 *       immediately, even before the cancelled call has returned.
 * @note An attempt that has not established the session after 30 seconds
 *       returns MOQ_ERROR_TIMEOUT "Connection timeout after 30 seconds" (the
 *       callback receives MOQ_STATE_FAILED). Any other failure to connect
 *       (connection refused, network, TLS or MoQ setup error) returns
 *       MOQ_ERROR_CONNECTION_FAILED.
 * @note An invalid URL is rejected before the callback is stored or invoked.
 * @note The build's draft must match the relay's; moq_version() names it.
 * @note connection_callback: CONNECTING, then CONNECTED or FAILED, run on the
 *       calling thread. If an established session later ends on its own (relay
 *       closed it, network lost, token expired) the callback receives
 *       MOQ_STATE_FAILED (session error) or MOQ_STATE_DISCONNECTED (clean close)
 *       on a library thread, and moq_is_connected() returns false; call
 *       moq_connect() again to reconnect (allowed from inside the callback).
 *       Inside that callback, and only there, moq_last_error() returns why the
 *       session ended, as "Session ended: <transport or relay error>", e.g. the
 *       close code and reason the relay gave. A relay may accept the connection
 *       and then end the session because the token in the URL path is missing,
 *       wrong or expired: that arrives as CONNECTED followed by FAILED, and the
 *       reason is the only way to tell it from a network loss. The text, like
 *       the text of a failed connect, has the URL's path, each path segment,
 *       query string and values and userinfo replaced by "<redacted>" (parts
 *       shorter than 4 characters are left as they are). moq_disconnect() reports
 *       MOQ_STATE_DISCONNECTED once and suppresses any later session-end report.
 *       Callbacks run without internal locks held and may call into the library;
 *       moq_disconnect() and moq_client_destroy() called from another thread wait
 *       for a running callback to return, so a callback must not wait on a thread
 *       that is calling them.
 * @note Draft 07 (with_moq_draft07): WebTransport only
 * @note Draft 14 (with_moq): WebTransport (raw QUIC planned for future release)
 * @note Draft 18 (with_moq_draft18, Cloudflare's hosted relay): WebTransport only.
 *       The URL path is sent unchanged in the WebTransport CONNECT request, so a
 *       relay connection token may be carried there
 *       (e.g. "https://relay.example.com/<TOKEN>"). Logs and error messages name
 *       only scheme, host and port. A path longer than 1024 bytes, or with
 *       empty segments or percent-encoded characters, is rejected with
 *       MOQ_ERROR_INVALID_ARGUMENT.
 */
MOQ_API MoqResult moq_connect(
    MoqClient* client,
    const char* url,
    MoqConnectionCallback connection_callback,
    void* user_data
);

/**
 * Disconnect from the MoQ relay
 * @param client Client handle
 * @return Result of the disconnection
 *
 * @note Draft 18: closes the WebTransport session (code 0). The close is sent
 *       in the background; the call does not wait for the relay. Everything
 *       that belonged to the session stops with it: its subscribers report
 *       moq_is_subscribed() false ("session ended") and receive no more
 *       data, its publishers fail with MOQ_ERROR_NOT_CONNECTED, its
 *       announced namespaces and announce listener are forgotten. Those
 *       handles still have to be destroyed. moq_client_destroy() does the
 *       same without the MOQ_STATE_DISCONNECTED callback.
 * @note Draft 07 and Draft 14: the session's task is aborted and the handles
 *       are dropped, which ends the connection once nothing else holds it.
 */
MOQ_API MoqResult moq_disconnect(MoqClient* client);

/**
 * Check if client is currently connected
 * @param client Client handle
 * @return true if connected, false otherwise
 */
MOQ_API bool moq_is_connected(const MoqClient* client);

/* ───────────────────────────────────────────────
 * Publishing
 * ─────────────────────────────────────────────── */

/**
 * Announce a namespace for publishing
 * @param client Client handle
 * @param namespace_str Namespace to announce
 * @return Result of the announcement
 *
 * @note The call never waits for the relay and may be made from any thread,
 *       including a frame thread and callbacks: it checks its arguments,
 *       hands the request to the session and returns MOQ_OK. MOQ_OK therefore
 *       means "request started", not "relay accepted".
 * @note Draft 18: the relay's answer is followed in the background. If the
 *       relay refuses the namespace (for example a connection with a
 *       subscribe-only token: moq-relay-ietf answers UNINTERESTED), or ends it
 *       later, the reason is kept with the namespace and reported by the next
 *       calls that use it:
 *       - moq_create_publisher_ex() returns NULL, and moq_last_error() gives
 *         e.g. "Relay refused the namespace: UNINTERESTED (0x20); this
 *         connection may not be allowed to publish";
 *       - moq_publish_data() on a publisher created before the answer arrived
 *         returns MOQ_ERROR_CONNECTION_FAILED with the same text.
 *       The session stays connected. Calling moq_announce_namespace() again
 *       for such a namespace clears the reason and sends a new request;
 *       publishers created before must be destroyed and created again.
 *       Announcing a namespace that is pending or accepted fails with
 *       MOQ_ERROR_INTERNAL "Namespace already announced", as before.
 * @note Draft 07 and Draft 14: a refusal by the relay is not reported, and
 *       publishing then fails with "Failed to create subgroup: cancelled ...".
 * @note Draft 18: the announcement is sent as PUBLISH_NAMESPACE. Namespaces
 *       with an empty field (e.g. "", "a//b", "/a", "a/") are rejected with
 *       MOQ_ERROR_INVALID_ARGUMENT; at most 32 fields. The same rules apply
 *       to the namespace of moq_create_publisher_ex() and moq_subscribe(),
 *       which also reject a namespace plus track name longer than 4096 bytes
 *       (they return NULL; see moq_last_error()).
 */
MOQ_API MoqResult moq_announce_namespace(MoqClient* client, const char* namespace_str);

/**
 * Create a publisher for a specific track (defaults to stream mode)
 * @param client Client handle
 * @param namespace_str Namespace of the track
 * @param track_name Name of the track
 * @return Handle to the publisher or NULL on failure
 * @deprecated Use moq_create_publisher_ex() to specify delivery mode
 */
MOQ_API MoqPublisher* moq_create_publisher(
    MoqClient* client,
    const char* namespace_str,
    const char* track_name
);

/**
 * Create a publisher for a specific track with explicit delivery mode
 * @param client Client handle
 * @param namespace_str Namespace of the track
 * @param track_name Name of the track
 * @param delivery_mode Delivery mode (datagram or stream)
 * @return Handle to the publisher or NULL on failure
 *
 * @note Never waits for the relay. It may be called straight after
 *       moq_announce_namespace(), before the relay has answered the announce.
 *       Draft 18: if the relay has already refused or ended the namespace it
 *       returns NULL and moq_last_error() gives the relay's reason; if that
 *       answer arrives later, moq_publish_data() reports it.
 */
MOQ_API MoqPublisher* moq_create_publisher_ex(
    MoqClient* client,
    const char* namespace_str,
    const char* track_name,
    MoqDeliveryMode delivery_mode
);

/**
 * Destroy a publisher
 * @param publisher Publisher handle
 * @note Stream mode, draft 18: the open group ends at once; its payloads are
 *       still delivered. After moq_disconnect() or the end of the session,
 *       nothing more is sent; the open group ends 20 ms after it started.
 */
MOQ_API void moq_publisher_destroy(MoqPublisher* publisher);

/**
 * Publish data on a track
 * @param publisher Publisher handle
 * @param data Data buffer to publish
 * @param data_len Length of data
 * @param delivery_mode Delivery mode (datagram or stream)
 * @return Result of the publish operation
 *
 * @note Never waits for the relay or the network: the payload is copied into
 *       the track and sent by the session in the background. A relay that is
 *       slow does not slow this call down. A payload is delivered to the
 *       subscriptions that exist when it is sent; it is not kept for
 *       subscribers that arrive later. This includes payloads published
 *       between moq_announce_namespace() and the relay's acceptance: they
 *       return MOQ_OK and reach nobody, because no subscription can exist yet.
 * @note Stream mode, draft 18: when a payload of this publisher has waited more
 *       than 500 ms to be sent, returns MOQ_ERROR_BACKLOGGED and does not take
 *       the new one. The publisher and the session stay good: publish again
 *       later, no new publisher and no reconnect. What was refused is a gap to
 *       subscribers, so after refusing a video frame, publish nothing until
 *       the next keyframe. A track nobody subscribes to never refuses.
 * @note Draft 18: when the relay refused or ended the publisher's namespace,
 *       returns MOQ_ERROR_CONNECTION_FAILED with the relay's reason
 *       ("Relay refused the namespace: ..." or "The namespace ended: ...").
 *       The session itself may still be connected; check moq_is_connected().
 *       After moq_disconnect(), or once the publisher's session has ended, it
 *       returns MOQ_ERROR_NOT_CONNECTED ("Not connected: the publisher's
 *       session has ended"); a publisher does not outlive its session, so
 *       destroy it and create a new one after connecting again.
 * @note Datagram mode: each payload must fit in one QUIC datagram, minus the
 *       MoQ datagram header. Draft 18: a larger payload is refused with
 *       MOQ_ERROR_INVALID_ARGUMENT (message and moq_last_error() give the size
 *       and the limit) and the track keeps working. The limit is 1127 bytes,
 *       what every QUIC path carries after QUIC, WebTransport and MoQ headers,
 *       or less if the connection to the relay allows less. It is not raised
 *       when the connection allows more, because the relay's connections to
 *       subscribers may not, and one oversized datagram ends the track for a
 *       subscriber. Larger payloads need stream mode. Draft 07 and
 *       Draft 14 builds do not check: an oversized payload returns MOQ_OK but
 *       ends delivery of the track to its subscribers.
 */
MOQ_API MoqResult moq_publish_data(
    MoqPublisher* publisher,
    const uint8_t* data,
    size_t data_len,
    MoqDeliveryMode delivery_mode
);

/* ───────────────────────────────────────────────
 * Subscribing
 * ─────────────────────────────────────────────── */

/**
 * Subscribe to a track
 * @param client Client handle
 * @param namespace_str Namespace of the track
 * @param track_name Name of the track
 * @param data_callback Callback for received data
 * @param user_data User context pointer passed to callbacks
 * @return Handle to the subscriber or NULL on failure
 *
 * @note The call returns before the relay has answered; a non-NULL handle
 *       does not mean the relay accepted the subscription.
 * @note Draft 18: the library keeps the subscription alive. If the relay
 *       refuses it (for example because nothing publishes the track yet) or
 *       it ends (the publisher stopped, restarted or was replaced), the
 *       library subscribes again by itself: after 250 ms, then 500 ms, 1 s and
 *       every 2 s; every 5 s once it has waited 2 minutes and every 10 s once
 *       it has waited 10 minutes; until the relay accepts, or until
 *       moq_unsubscribe(), moq_subscriber_destroy() or the end of the session.
 *       A receiver may therefore be started before its sender, and picks a
 *       sender that restarts up again: within 2 s of the track being published
 *       if it waited less than 2 minutes, within 10 s at worst. After a
 *       subscription was active for 10 s the schedule starts over.
 *       Each attempt uses one of the session's request IDs, which all
 *       subscribes and announces of a session share; a moq-rs relay ends a
 *       session that has used 65,536. Tracks that wait for hours use 6 a
 *       minute each: 3 waiting tracks last about 60 hours, 10 about 18 hours.
 *       The session then ends with MOQ_STATE_FAILED and the reason "relay
 *       closed the session: TOO_MANY_REQUESTS ..."; connect again.
 *       moq_is_subscribed() tells whether the subscription is active now.
 *       Data arrives only while it is active, not necessarily in publish
 *       order (see MoqDeliveryMode). Every SUBSCRIBE carries the Largest Object filter
 *       ("start after the largest object you have"), so a new period starts
 *       with what the relay receives after it accepted the subscription, and
 *       objects published while the subscription was not active are not
 *       delivered later. What is not guaranteed:
 *       - When a subscription is the first to reach a publisher (the relay
 *         had no content of the track yet), what the publisher still holds is
 *         delivered too, before the live objects: in stream mode its newest
 *         8 groups, on a local moq-relay-ietf about 190 ms of objects
 *         published at 120 Hz or 240 ms at 50 Hz (Draft 07 and 14 builds:
 *         8 objects); on a track that publishes rarely, its last 8 groups,
 *         however old. In datagram mode, the one latest datagram. When the
 *         relay already serves the track, a new subscription starts with the
 *         object after the largest the relay has, also in the middle of a
 *         group.
 *       - No object was delivered twice across unsubscribe/resubscribe or
 *         the library's own resubscribes in tests against moq-relay-ietf
 *         (stream and datagram), but the protocol does not promise it, and
 *         object numbers start again when a sender restarts. A receiver that
 *         cannot tolerate a repeated or stale object must check for it in
 *         its own payload.
 *       The subscriber does not outlive its session: after the connection
 *       callback reported FAILED or DISCONNECTED, destroy it, and subscribe
 *       again after moq_connect().
 *       A client can have one subscriber per namespace and track: a second
 *       moq_subscribe() or moq_subscribe_catalog() for the same track
 *       returns NULL (moq_last_error(): "Already subscribed to ..."). After
 *       moq_unsubscribe() or moq_subscriber_destroy() of the first has
 *       returned, the track can be subscribed to again at once.
 * @note Draft 07 and Draft 14: one attempt only. If the relay refuses it,
 *       no data arrives and nothing reports it.
 */
MOQ_API MoqSubscriber* moq_subscribe(
    MoqClient* client,
    const char* namespace_str,
    const char* track_name,
    MoqDataCallback data_callback,
    void* user_data
);

/**
 * Unsubscribe and destroy a subscriber
 * @param subscriber Subscriber handle
 */
MOQ_API void moq_subscriber_destroy(MoqSubscriber* subscriber);

/**
 * Unsubscribe from a track without destroying the subscriber handle
 * 
 * This function stops receiving data from the track by:
 * - Stopping the reader (no more incoming data is processed)
 * - Ending the subscription at the relay, and (Draft 18) the library's
 *   attempts to renew it; moq_subscriber_destroy() does the same.
 *   On the wire moq-transport writes an UNSUBSCRIBE message on the
 *   subscription's own request stream and then finishes that stream
 *   (Draft 18), or sends UNSUBSCRIBE on the control stream (Draft 07/14).
 * - Marking the subscriber as unsubscribed
 * 
 * After calling this function:
 * - No more data callbacks will be invoked, and none is still running
 *   (unless the call was made from inside a library callback; see
 *   "Threading and blocking")
 * - moq_is_subscribed() will return false
 * - The subscriber handle remains valid but inactive
 * - Call moq_subscriber_destroy() to free the handle
 * 
 * @param subscriber Subscriber handle
 * @return MOQ_OK on success or if already unsubscribed,
 *         MOQ_ERROR_INVALID_ARGUMENT if subscriber is null
 * 
 * @note Thread-safe
 * @note Idempotent: safe to call multiple times
 * @note Available since: v0.2.0
 * 
 * Example usage:
 * @code
 *   MoqSubscriber* sub = moq_subscribe(client, "ns", "track", callback, NULL);
 *   // ... receive data ...
 *   
 *   // Stop receiving without destroying handle
 *   MoqResult result = moq_unsubscribe(sub);
 *   if (result.code == MOQ_OK) {
 *       // No longer receiving data
 *       // Can still query moq_is_subscribed(sub) == false
 *   }
 *   
 *   // When done, destroy the handle
 *   moq_subscriber_destroy(sub);
 * @endcode
 */
MOQ_API MoqResult moq_unsubscribe(MoqSubscriber* subscriber);

/**
 * Check if the subscriber is currently subscribed to a track
 * 
 * @param subscriber Subscriber handle
 * @return true if actively subscribed, false if null/unsubscribed/error
 * 
 * @note Draft 18: true only while the relay has accepted the subscription and
 *       not ended it. It is false straight after moq_subscribe() until the
 *       relay answers (normally a few tens of milliseconds), false while the
 *       track is not being published, and false after the session ended. When
 *       it returns false for a subscriber that was not unsubscribed,
 *       moq_last_error() on the same thread gives the latest reason, as
 *       "Subscription not active: <reason>" (the relay's refusal, the
 *       publisher's end-of-track code, or "session ended").
 * @note Draft 07 and Draft 14: true from moq_subscribe() until
 *       moq_unsubscribe(), whatever the relay answered.
 * @note Thread-safe
 * @note Available since: v0.2.0
 */
MOQ_API bool moq_is_subscribed(const MoqSubscriber* subscriber);

/* ───────────────────────────────────────────────
 * Namespace Announcement Discovery
 * ─────────────────────────────────────────────── */

/**
 * Subscribe to namespace announcements from other publishers
 * 
 * Registers a callback to be invoked when the relay forwards ANNOUNCE messages
 * from other publishers. This enables dynamic discovery of available namespaces
 * without knowing them in advance.
 * 
 * **Current Limitations:**
 * - Most relays (including Cloudflare) do not currently forward announcements
 *   to subscribers. This function prepares your application for future relay
 *   support of SUBSCRIBE_NAMESPACE or similar discovery mechanisms.
 * - Until relay support is available, the callback will not be invoked.
 * 
 * **Future Behavior (when relay support is available):**
 * - Callback will be invoked for each namespace announced by other publishers
 * - namespace_str: The announced namespace path (e.g., "mocap/performer1")
 * - track_name: Will be NULL for namespace-level announcements
 * 
 * @param client Client handle (must be connected)
 * @param callback Callback for namespace announcements (may be NULL to unregister)
 * @param user_data User context pointer passed to callback
 * @return MOQ_OK on success, error code on failure
 * 
 * @note Thread-safe
 * @note Callback may be invoked from a background thread
 * @note Call with callback=NULL to stop receiving announcements
 * @note Available since: v0.2.0
 * 
 * Example usage:
 * @code
 *   void on_namespace_announced(void* ctx, const char* ns, const char* track) {
 *       printf("Publisher available: %s\n", ns);
 *       // Now you can subscribe to tracks in this namespace
 *   }
 *   
 *   // Register for announcements (future-proofing)
 *   moq_subscribe_announces(client, on_namespace_announced, user_data);
 *   
 *   // For now, also use manual namespace specification
 *   // since relays don't forward announcements yet
 * @endcode
 */
MOQ_API MoqResult moq_subscribe_announces(
    MoqClient* client,
    MoqTrackCallback callback,
    void* user_data
);

/* ───────────────────────────────────────────────
 * Catalog Subscription (Track Discovery)
 * ─────────────────────────────────────────────── */

/**
 * Subscribe to a catalog track for automatic track discovery
 * 
 * The catalog track should publish JSON data conforming to the MoQ catalog format
 * (draft-ietf-moq-catalogformat). When catalog updates are received, the callback
 * is invoked with the parsed track list.
 * 
 * This enables applications to discover dynamically created tracks within a
 * known namespace without needing to know track names in advance.
 * 
 * Common catalog track names:
 * - "catalog" or "catalog.json" (convention for JSON catalogs)
 * - The init segment track name for CMAF workflows
 * 
 * @param client Client handle (must be connected)
 * @param namespace_str Namespace containing the catalog track
 * @param catalog_track_name Name of the catalog track (e.g., "catalog")
 * @param callback Callback for track list updates (may be NULL)
 * @param user_data User context pointer passed to callback
 * @return Subscriber handle for the catalog, or NULL on failure
 * 
 * @note Thread-safe
 * @note Callback may be invoked from a background thread; ensure thread-safe access
 *       to any shared data within the callback
 * @note If callback is NULL, the catalog is subscribed but no notifications are sent
 * 
 * Example usage:
 * @code
 *   void on_tracks_updated(void* ctx, const MoqTrackInfo* tracks, size_t count) {
 *       for (size_t i = 0; i < count; i++) {
 *           printf("Track: %s (codec: %s)\n", 
 *                  tracks[i].name, 
 *                  tracks[i].codec ? tracks[i].codec : "unknown");
 *       }
 *   }
 *   
 *   MoqSubscriber* catalog = moq_subscribe_catalog(
 *       client, "my-broadcast", "catalog", on_tracks_updated, NULL);
 *   if (catalog) {
 *       // Catalog subscription active, callback will fire on updates
 *   }
 * @endcode
 */
MOQ_API MoqSubscriber* moq_subscribe_catalog(
    MoqClient* client,
    const char* namespace_str,
    const char* catalog_track_name,
    MoqCatalogCallback callback,
    void* user_data
);

/* ───────────────────────────────────────────────
 * Utilities
 * ─────────────────────────────────────────────── */

/**
 * Free a string allocated by the FFI layer
 * @param str String to free
 */
MOQ_API void moq_free_str(const char* str);

/**
 * Get the version string of the MoQ FFI library
 * @return Version string (do not free)
 */
MOQ_API const char* moq_version(void);

/**
 * Get the last error message for the current thread
 * @return Error message string (do not free) or NULL if no error
 *
 * @note The value is only meaningful immediately after a call that failed
 *       on the same thread. A later successful call does not clear it: it
 *       keeps returning the last failure's text until another failure
 *       replaces it. Check the failing call's own result first, then read
 *       this. The returned pointer is valid until the next failure on this
 *       thread.
 * @note It is set, on the calling thread, when one of these fails:
 *       moq_connect() (result code not MOQ_OK), moq_disconnect() (NULL
 *       client), moq_announce_namespace() (result code not MOQ_OK),
 *       moq_create_publisher() / moq_create_publisher_ex() (NULL returned),
 *       moq_publish_data() (result code not MOQ_OK), moq_subscribe() /
 *       moq_subscribe_catalog() (NULL returned), and, in the Draft 18 build,
 *       moq_is_subscribed() (false for a subscriber that was not
 *       unsubscribed: the reason the subscription is not active).
 *       moq_unsubscribe() and moq_subscribe_announces() report errors only
 *       through their result.
 * @note It is also set on the library thread that reports the end of a
 *       session, immediately before the connection callback is invoked with
 *       MOQ_STATE_FAILED or MOQ_STATE_DISCONNECTED for a session that ended
 *       on its own: inside that callback it returns "Session ended: ...".
 * @note Connect-failure and session-end texts never contain the relay URL's
 *       path, query or userinfo (see moq_connect()).
 */
MOQ_API const char* moq_last_error(void);

#ifdef __cplusplus
}
#endif

#endif /* MOQ_FFI_H */
