#ifndef ISOCAST_LINUX_NVENC_H
#define ISOCAST_LINUX_NVENC_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct IcNvenc IcNvenc;

/* Failure classification written to *err_kind by ic_nvenc_probe/ic_nvenc_open. */
enum {
    IC_NVENC_OK = 0,
    IC_NVENC_ERR_TRANSIENT = 1,
    IC_NVENC_ERR_PERMANENT = 2,
    IC_NVENC_ERR_SESSION_LIMIT = 3,
};

/* Return code from ic_nvenc_set_rate when refused without modifying or
 * poisoning the live session (for example, dynamic bitrate is unsupported).
 */
#define IC_NVENC_REFUSED (-2)

/* Invoked synchronously while the encoded Annex-B bitstream is locked.
 * Must not call back into the encoder or retain `data` after returning.
 * Return 0 on success, -1 on failure.
 */
typedef int (*IcNvencPacketFn)(void *user, const uint8_t *data, size_t len);

/* Lightweight availability probe for device 0: loads driver symbols, shares the
 * refcounted floating CUDA context, opens a session and checks H.264 High / P4 /
 * NV12 support at 1280x720 without initializing an encoder or allocating
 * staging/bitstream buffers. Returns 0 on success, -1 on failure.
 */
int ic_nvenc_probe(int *err_kind, char *error, size_t error_cap);

/* Single caller at a time, but calls may move between threads. Live sessions
 * share one refcounted floating CUDA context on device 0; it need not match
 * the compositor GPU because input is a CPU copy, not an imported GPU resource.
 * Normal bitstream locks wait for completion like other synchronous driver
 * calls, without an OS-level timeout. Only the close drain polls with a deadline.
 *
 * Dimensions must be even, >=16, and fit 3840x2160 or 2160x3840; fps is 1..60.
 * gop is in frames (UINT32_MAX means infinite). qp=UINT32_MAX selects bitrate
 * control (cbr=0: capped VBR, cbr=1: CBR); otherwise qp must be 0..51.
 * QP 0 is not lossless H.264 High. kbps is ignored in fixed-QP mode.
 * profile is 0 for High, 1 for Constrained Baseline.
 * open returns NULL on failure (setting *err_kind if non-NULL).
 * Errors are NUL-terminated when error != NULL and error_cap > 0.
 */
IcNvenc *ic_nvenc_open(uint32_t width, uint32_t height, uint32_t fps,
                      uint32_t kbps, uint32_t gop, uint32_t qp, uint32_t cbr,
                      uint32_t profile, int *err_kind,
                      char *error, size_t error_cap);

/* Annex-B SPS/PPS are available immediately after open, before any frames.
 * On insufficient capacity, written is the required size; headers may be
 * retried. All other output lengths are valid only on success.
 */
int ic_nvenc_headers(IcNvenc *encoder, uint8_t *out, size_t capacity,
                     size_t *written, char *error, size_t error_cap);

/* On a live encoder, borrow its initialized pinned input (NULL after failure).
 * size and pitch must be non-NULL. End the borrow before any other call.
 * Write width active bytes per row, height Y rows followed by height/2 UV rows.
 */
uint8_t *ic_nvenc_staging(IcNvenc *encoder, size_t *size, size_t *pitch);

/* Submit the filled staging buffer, limited-range BT.709.
 * Success invokes on_packet once with the locked Annex-B access unit, with the
 * supplied pts, then unlocks the bitstream before returning.
 * force_idr is 0 or 1; keyframe is 1 only for an IDR picture.
 * On ANY encode error the caller must stop this stream and close: a frame
 * may have been accepted, and retrying could lose or duplicate it.
 */
int ic_nvenc_encode(IcNvenc *encoder, int64_t pts, uint32_t force_idr,
                    IcNvencPacketFn on_packet, void *user,
                    int64_t *output_pts, uint32_t *keyframe,
                    char *error, size_t error_cap);

/* Bitrate sessions only. Preserves GOP, dimensions and rate-control mode;
 * no reset or forced IDR. Returns 0 on success, IC_NVENC_REFUSED (-2) when
 * rejected without changing the session, or -1 on a terminal driver failure.
 */
int ic_nvenc_set_rate(IcNvenc *encoder, uint32_t kbps, uint32_t fps,
                      char *error, size_t error_cap);

/* NULL-safe. Guards all NVENC and CUDA teardown on a successful context push.
 * Sends EOS and performs a bounded drain only for healthy sessions (or an
 * accepted NEED_MORE_INPUT frame), never re-blocking after a lock failure or
 * lost device. Releases this session's reference to the shared CUDA context.
 */
void ic_nvenc_close(IcNvenc *encoder);

#ifdef __cplusplus
}
#endif

#endif
