#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

// Out-of-process, Seatbelt-sandboxed Vorbis decoder (stb_vorbis v1.25).
// The daemon never calls stb_vorbis directly; header parsing and packet
// decoding run solely inside `isocastd --vorbis-decode`.

enum {
    ISO_VORBIS_MAX_CHILDREN = 16,
    ISO_VORBIS_MAX_OPEN_CHILDREN = 14, // leaves 2 slots for overlapping loop restarts
    ISO_VORBIS_MAX_HEADERS_TOTAL = 4u * 1024u * 1024u,
    ISO_VORBIS_MAX_PACKET_BYTES = 1024u * 1024u,
    ISO_VORBIS_BATCH_MAX_PKTS = 16u,
    ISO_VORBIS_BATCH_MAX_PAYLOAD = 1024u * 1024u + 16u * 4u,
    ISO_VORBIS_MAX_FRAMES_PER_PKT = 8192u,
};

typedef struct IsoVorbisChild IsoVorbisChild;
typedef bool (*IsoVorbisCancelFn)(uint32_t cancelId);

// Spawn a sandboxed `--vorbis-decode` child and parse the three Vorbis header
// packets (ident, comment, setup) inside it. Returns NULL on error, timeout,
// cancellation, or when the child-process cap is reached (setting *busyOut).
IsoVorbisChild *isoVorbisChildOpen(const uint8_t *h0, size_t l0,
                                   const uint8_t *h1, size_t l1,
                                   const uint8_t *h2, size_t l2,
                                   uint32_t wantChannels, bool isRestart,
                                   IsoVorbisCancelFn cancelFn, uint32_t cancelId,
                                   uint32_t *sampleRateOut, bool *busyOut);

// Decode a batch of `pktCount` (1..=ISO_VORBIS_BATCH_MAX_PKTS) packets encoded
// in `payload` as concatenated (uint32_t LE length, packet bytes).
// On true, `*pcmBuf` holds `*framesOut * channels` interleaved, finite,
// [-1.0, 1.0]-clamped float32 samples; if `*streamErrOut` is true, a later
// packet in the batch failed and the child has been terminated and reaped.
// On false, the RPC failed (crash, timeout, RSS cap, cancel, or bad reply)
// and the child has been terminated and reaped.
bool isoVorbisChildDecodeBatch(IsoVorbisChild *v,
                               const uint8_t *payload, size_t payloadLen,
                               uint32_t pktCount,
                               IsoVorbisCancelFn cancelFn, uint32_t cancelId,
                               uint8_t **pcmBuf, size_t *pcmCap,
                               uint32_t *framesOut, bool *streamErrOut);

// Thread-safe: mark cancelled and immediately SIGKILL a running child so an
// in-flight poll() wakes without waiting for the timeout. Does not close fds
// or reap the pid (the owner thread / Destroy owns that).
void isoVorbisChildCancel(IsoVorbisChild *v);

// Owner-thread only: terminate, reap, and release the global child slot while
// keeping `v` valid for concurrent isoVorbisChildCancel calls until Destroy.
void isoVorbisChildClose(IsoVorbisChild *v);

// Owner-thread only (once no concurrent Cancel is possible): close and free.
void isoVorbisChildDestroy(IsoVorbisChild *v);

// Child entry point invoked by main.blood for `--vorbis-decode`. Does not
// return (exits via _exit after entering a deny-default Seatbelt sandbox).
uint8_t iso_vorbis_child_main(void);
