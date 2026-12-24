/*
 * isoflac.h — C11 ABI for libisoflac.a (Blood v0.0.21, caps: [], zero unsafe).
 *
 * Streaming 16/24-bit lossless FLAC encoder (1–8 channels, 4,096-sample blocks,
 * RFC 9639) wrapping Blood's SIMD pkg/flac, plus ISOBMFF fLaC/dfLa box writers
 * and a caller-owned-sink standalone .flac stream writer.
 *
 * Built with:
 *   blood build --release --opt 3 --lto thin --emit staticlib \
 *     --rt-prefix isoflac --emit-header isoflac.generated.h \
 *     isoflac -o libisoflac.a
 *
 * Prototypes match `isoflac.generated.h` identically (verified by including
 * both headers in one C11 translation unit with -Wall -Wextra -Werror).
 *
 * Threading & aliasing:
 *   - Call `isoflac_thread_enter()` once on each foreign host thread before
 *     calling into libisoflac (registers the thread-exit cleanup hook) and
 *     `isoflac_thread_leave()` before that thread exits or retires its arena.
 *   - Handles are generational, type-tagged uint64_t values (0 is invalid).
 *     They may move between threads; concurrent calls on the same handle fail
 *     with ISOFLAC_ERR_BUSY (-5) instead of racing.
 *   - Slice arguments cross as (ptr, len). (NULL, 0) is empty; (NULL, len > 0)
 *     traps on entry. Mutable output slices must not overlap any other slice
 *     argument. On a trap, the entry returns 0 and sets
 *     `isoflac_last_trap_code()` (non-zero) on the calling thread.
 *   - Steady-state encoding (`isoflac_encoder_encode_frame`,
 *     `isoflac_stream_push`, `isoflac_stream_finish`, and all header/box
 *     getters) performs 0 Blood heap allocations after `isoflac_encoder_open`.
 *   - Platform note: Blood v0.0.21 `--emit staticlib` supports arm64 Apple
 *     Mach-O and Linux ELF (x86-64/arm64, glibc/musl); Windows has no `.lib`
 *     staticlib writer (only `--emit cdylib` `.dll`).
 */
#ifndef ISOFLAC_H
#define ISOFLAC_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define ISOFLAC_ABI_VERSION            1u
#define ISOFLAC_DEFAULT_SAMPLE_RATE    48000u
#define ISOFLAC_MAX_SAMPLE_RATE        1048575u
#define ISOFLAC_BLOCK_SAMPLES          4096u
#define ISOFLAC_STREAMINFO_BYTES       34u
#define ISOFLAC_STREAM_HEADER_BYTES    42u
#define ISOFLAC_DFLA_PAYLOAD_BYTES     42u  /* version(1)+flags(3)+STREAMINFO block(38) */
#define ISOFLAC_DFLA_BOX_BYTES         50u  /* size(4)+"dfLa"(4)+42 B payload */
#define ISOFLAC_MP4_SAMPLE_ENTRY_BYTES 86u  /* AudioSampleEntry v0 (36 B)+dfLa box (50 B) */

/* Status / negative error codes */
#define ISOFLAC_OK                     0
#define ISOFLAC_ERR_HANDLE             (-1) /* null, stale, or wrong-type handle */
#define ISOFLAC_ERR_BUFFER             (-2) /* output buffer smaller than required bound */
#define ISOFLAC_ERR_INPUT              (-3) /* invalid format, empty/unaligned/oversized PCM */
#define ISOFLAC_ERR_STATE              (-4) /* already finished or mixed frame/stream mode */
#define ISOFLAC_ERR_BUSY               (-5) /* handle currently claimed by another thread */
#define ISOFLAC_ERR_UNSUPPORTED        (-6) /* e.g. sample_rate > 65535 for MP4 entry v0 */

/* Version & stateless sizing */
extern uint32_t isoflac_abi_version(void);
extern uint32_t isoflac_block_samples(void);
extern int64_t isoflac_max_frame_bytes_for(uint32_t channels, uint32_t bits_per_sample);
extern uint64_t isoflac_heap_allocs(void);

/* Encoder lifecycle & inspection */
extern uint64_t isoflac_encoder_open(uint32_t sample_rate, uint32_t channels, uint32_t bits_per_sample);
extern int32_t isoflac_encoder_close(uint64_t handle);
extern int64_t isoflac_encoder_max_frame_bytes(uint64_t handle);
extern int64_t isoflac_encoder_total_samples(uint64_t handle);
extern int64_t isoflac_encoder_frames_encoded(uint64_t handle);
extern int64_t isoflac_encoder_pending_samples(uint64_t handle);
extern int32_t isoflac_encoder_is_finished(uint64_t handle);

/* Frame-mode encoding (for ISOBMFF MP4 / Matroska packets; 1..=4096 samples/ch) */
extern int64_t isoflac_encoder_encode_frame(uint64_t handle, const uint8_t *pcm_le_ptr, size_t pcm_le_len, uint8_t *out_ptr, size_t out_len);

/* Headers & ISOBMFF boxes (reflect all frames encoded so far; non-mutating) */
extern int32_t isoflac_encoder_streaminfo(uint64_t handle, uint8_t *out_ptr, size_t out_len);
extern int32_t isoflac_encoder_stream_header(uint64_t handle, uint8_t *out_ptr, size_t out_len);
extern int32_t isoflac_encoder_dfla(uint64_t handle, uint8_t *out_ptr, size_t out_len);
extern int32_t isoflac_encoder_dfla_box(uint64_t handle, uint8_t *out_ptr, size_t out_len);
extern int32_t isoflac_encoder_mp4_sample_entry(uint64_t handle, uint8_t *out_ptr, size_t out_len);

/* Chunked standalone .flac stream writer (caller patches out_header at offset 0) */
extern int32_t isoflac_stream_begin(uint64_t handle, uint8_t *out_ptr, size_t out_len);
extern int64_t isoflac_stream_push_bound(uint64_t handle, uint64_t pcm_bytes);
extern int64_t isoflac_stream_push(uint64_t handle, const uint8_t *pcm_le_ptr, size_t pcm_le_len, uint8_t *out_ptr, size_t out_len);
extern int64_t isoflac_stream_finish(uint64_t handle, uint8_t *out_tail_ptr, size_t out_tail_len, uint8_t *out_header_ptr, size_t out_header_len);

/* Prefixed Blood embedding runtime hooks (--rt-prefix isoflac) */
extern int32_t isoflac_thread_enter(void);
extern void isoflac_thread_leave(void);
extern int32_t isoflac_last_trap_code(void);
extern const char *isoflac_last_trap_msg(void);
extern int32_t isoflac_cdylib_last_trap(void);

#ifdef __cplusplus
}
#endif

#endif /* ISOFLAC_H */
