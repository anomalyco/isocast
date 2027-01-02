#ifndef BLOOD_DXGI_H
#define BLOOD_DXGI_H

#include <stddef.h>
#include <stdint.h>
#include <d3d11_3.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    BLOOD_DXGI_MAX_BANKS = 64,
    BLOOD_DXGI_MAX_SLOTS = 64,
    BLOOD_DXGI_SHARED = 1,
    BLOOD_DXGI_INVALID = -1,
    BLOOD_DXGI_IN_USE = -2,
    BLOOD_DXGI_STALE = -3,
    BLOOD_DXGI_ALLOC = -4,
    BLOOD_DXGI_RANGE = -5,
    BLOOD_DXGI_UNSUPPORTED = -6,
    BLOOD_DXGI_ADAPTER = -7,
    BLOOD_DXGI_TIMEOUT = -8,
    BLOOD_DXGI_REMOVED = -9
};

typedef struct BloodDxgiStatus {
    uint64_t generation;
    uint64_t luid;
    int32_t removed_hr;
    uint32_t retiring;
    uint32_t replaced;
    uint32_t pins;
    uint32_t bank_count;
    uint32_t external_pins;
    uint32_t export_count;
    uint32_t quarantined;
    uint32_t test_hold;
    uint32_t first_banks[8];
} BloodDxgiStatus;

/* Token = bank:16 | slot:16 | generation:32. Generations start at 1 and
 * increase until free_bank; quiesce all consumers before reusing a bank. */
int32_t blood_dxgi_alloc_bank(uint16_t bank, uint16_t slots, uint32_t width,
                              uint32_t height, uint32_t format, uint32_t flags,
                              uint64_t adapter_luid);
int32_t blood_dxgi_free_bank(uint16_t bank);
int32_t blood_dxgi_activate(uint64_t token);
int32_t blood_dxgi_deactivate(uint64_t token);
int32_t blood_dxgi_alias_external(uint64_t dst, uint64_t src);
int32_t blood_dxgi_unbind(uint64_t token);
uint64_t blood_dxgi_adapter_luid(void);
int32_t blood_dxgi_adapter_info(uint64_t *luid, char *name, size_t cap, int32_t *warp, int32_t *opened);
int32_t blood_dxgi_is_split(uint64_t token);
int32_t blood_dxgi_native_format(uint32_t format);

/* Only textures owned by this device can be bound directly. Binding retains
 * the texture. copy_texture returns one owned reference or NULL for stale or
 * split tokens. copy_surface retains both textures atomically; release each
 * non-NULL member. A native planar texture uses texture[0] for both views. */
typedef struct BloodDxgiSurface {
    ID3D11Texture2D *texture[2];
    DXGI_FORMAT format;
    UINT width, height;
} BloodDxgiSurface;

int32_t blood_dxgi_bind_external(uint64_t token, ID3D11Texture2D *texture);
ID3D11Texture2D *blood_dxgi_copy_texture(uint64_t token);
int32_t blood_dxgi_copy_surface(uint64_t token, BloodDxgiSurface *out);

/* One pin keeps the borrowed device and immediate context alive. Pass 0 to
 * share the current device or choose hardware first, WARP second. Serialize
 * all immediate-context use with the submit lock. Do not reacquire that lock
 * around registry transfers, which already take it. */
int32_t blood_dxgi_acquire(uint64_t luid, ID3D11Device **device, ID3D11DeviceContext **context);
void blood_dxgi_release(void);
void blood_dxgi_lock_context(void);
void blood_dxgi_unlock_context(void);

/* Device-loss detection and idle replacement.
 * blood_dxgi_removed_reason returns 0 when healthy (or when the registry is
 * busy on a cold open) and latches the failing HRESULT once removed.
 * blood_dxgi_device_removed checks a caller-held device without taking the
 * registry lock and latches any failing GetDeviceRemovedReason. Callers must
 * hold a live DXGI pin on `device` so a stale-generation device cannot
 * re-latch removal after an idle replacement. */
int32_t blood_dxgi_removed_reason(void);
int32_t blood_dxgi_device_removed(ID3D11Device *device);
int32_t blood_dxgi_is_retiring(void);
void blood_dxgi_quarantine_pin(void);
void blood_dxgi_status(BloodDxgiStatus *out);
int32_t blood_dxgi_replace_idle(uint32_t timeout_ms, BloodDxgiStatus *out);
/* Isolated test hook (gated by caller on ISOCAST_SOCKET + developer mode):
 * op 0 = release test hold pin(s), 1 = inject removal, 2 = hold pin + inject
 * removal, 3 = hold quarantined pin + inject removal. Returns 0 on success. */
int32_t blood_dxgi_test_inject(uint32_t op);

/* NT handles are process-local. DuplicateHandle for another process and
 * close the original exactly once. Import retains the resource, not the
 * handle. Use acquire_key / release_key around each owner's GPU work. */
int32_t blood_dxgi_create_shared_handle(uint64_t token, uint64_t *out);
int32_t blood_dxgi_close_shared_handle(uint64_t handle);
int32_t blood_dxgi_import_shared_handle(uint64_t token, uint64_t handle);
int32_t blood_dxgi_acquire_key(uint64_t token, uint64_t key, uint32_t timeout_ms);
int32_t blood_dxgi_release_key(uint64_t token, uint64_t key);

/* Tight rows on read. A padded source pitch is accepted on upload. */
int32_t blood_dxgi_plane_info(uint64_t token, uint32_t plane, uint32_t *w, uint32_t *h, uint32_t *pitch);
int32_t blood_dxgi_read_plane(uint64_t token, uint32_t plane, uint8_t *dst,
                              size_t len, uint32_t *pitch, uint32_t *height);
int32_t blood_dxgi_write_plane(uint64_t token, uint32_t plane, const uint8_t *src,
                               size_t len, uint32_t pitch);

#ifdef __cplusplus
}
#endif
#endif
