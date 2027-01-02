#!/bin/sh
# Build the static VP8 (vendored libvpx 1.17.0, BSD-3-Clause) and Vorbis
# (vendored stb_vorbis v1.25, MIT/Unlicense) decoder archive for macOS arm64.
set -eu

here="$(cd "$(dirname "$0")" && pwd)"
vpx="$here/native/vendor/libvpx"
stb="$here/native/vendor/stb_vorbis.c"
out="$here/codecs"
lib="$out/lib/libisocast_codecs.a"
cc="${CC:-clang}"
minos="${MACOSX_DEPLOYMENT_TARGET:-14.4}"
jobs="${BLOOD_JOBS:-4}"

if [ ! -f "$vpx/vpx/vpx_decoder.h" ] || [ ! -f "$vpx/config/vpx_config.c" ]; then
    echo "build-codecs.sh: missing libvpx sources at $vpx" >&2
    exit 1
fi
if [ ! -f "$stb" ]; then
    echo "build-codecs.sh: missing stb_vorbis.c at $stb" >&2
    exit 1
fi

# Always rebuild cleanly so edits to any vendored source, header, config,
# compiler, or deployment target can never leave a stale archive behind.
obj="$out/obj"
rm -rf "$out"
mkdir -p "$obj" "$out/lib" "$out/include/vpx"

# Vendored libvpx 1.17.0 (commit 6df3ec34557879fff673706f4a1d9fbd0f3a6f0e),
# arm64 NEON, VP8 decode only.
cat > "$obj/sources.txt" <<'EOF'
vp8/common/alloccommon.c
vp8/common/arm/loopfilter_arm.c
vp8/common/arm/neon/bilinearpredict_neon.c
vp8/common/arm/neon/copymem_neon.c
vp8/common/arm/neon/dc_only_idct_add_neon.c
vp8/common/arm/neon/dequant_idct_neon.c
vp8/common/arm/neon/dequantizeb_neon.c
vp8/common/arm/neon/idct_blk_neon.c
vp8/common/arm/neon/iwalsh_neon.c
vp8/common/arm/neon/loopfiltersimplehorizontaledge_neon.c
vp8/common/arm/neon/loopfiltersimpleverticaledge_neon.c
vp8/common/arm/neon/mbloopfilter_neon.c
vp8/common/arm/neon/shortidct4x4llm_neon.c
vp8/common/arm/neon/sixtappredict_neon.c
vp8/common/arm/neon/vp8_loopfilter_neon.c
vp8/common/blockd.c
vp8/common/dequantize.c
vp8/common/entropy.c
vp8/common/entropymode.c
vp8/common/entropymv.c
vp8/common/extend.c
vp8/common/filter.c
vp8/common/findnearmv.c
vp8/common/generic/systemdependent.c
vp8/common/idct_blk.c
vp8/common/idctllm.c
vp8/common/loopfilter_filters.c
vp8/common/mbpitch.c
vp8/common/modecont.c
vp8/common/quant_common.c
vp8/common/reconinter.c
vp8/common/reconintra.c
vp8/common/reconintra4x4.c
vp8/common/rtcd.c
vp8/common/setupintrarecon.c
vp8/common/swapyv12buffer.c
vp8/common/treecoder.c
vp8/common/vp8_loopfilter.c
vp8/decoder/dboolhuff.c
vp8/decoder/decodeframe.c
vp8/decoder/decodemv.c
vp8/decoder/detokenize.c
vp8/decoder/onyxd_if.c
vp8/decoder/threading.c
vp8/vp8_dx_iface.c
vpx_dsp/arm/intrapred_neon.c
vpx_dsp/bitreader_buffer.c
vpx_dsp/bitreader.c
vpx_dsp/intrapred.c
vpx_dsp/prob.c
vpx_dsp/skin_detection.c
vpx_dsp/vpx_dsp_rtcd.c
vpx_mem/vpx_mem.c
vpx_ports/aarch64_cpudetect.c
vpx_scale/generic/gen_scalers.c
vpx_scale/generic/vpx_scale.c
vpx_scale/generic/yv12config.c
vpx_scale/generic/yv12extend.c
vpx_scale/vpx_scale_rtcd.c
vpx_util/vpx_thread.c
vpx_util/vpx_write_yuv_frame.c
vpx/src/vpx_codec.c
vpx/src/vpx_decoder.c
vpx/src/vpx_encoder.c
vpx/src/vpx_image.c
config/vpx_config.c
EOF

xargs -P "$jobs" -I{} sh -c '
    rel="$1"
    name=$(printf "%s" "$rel" | tr "/" "_")
    exec "$2" -c -O3 -std=gnu11 -arch arm64 -march=armv8-a -mmacosx-version-min="$3" \
        -DNDEBUG -w -I"$4/config" -I"$4" "$4/$rel" -o "$5/${name%.c}.o"
' _ {} "$cc" "$minos" "$vpx" "$obj" < "$obj/sources.txt"

"$cc" -c -O2 -std=c11 -arch arm64 -mmacosx-version-min="$minos" \
    -DNDEBUG -w \
    -DSTB_VORBIS_NO_PULLDATA_API \
    -DSTB_VORBIS_NO_STDIO \
    -DSTB_VORBIS_NO_INTEGER_CONVERSION \
    -DSTB_VORBIS_NO_COMMENTS \
    -DSTB_VORBIS_MAX_CHANNELS=2 \
    "$stb" -o "$obj/stb_vorbis.o"

ar rcs "$lib" "$obj"/*.o
rm -rf "$obj"

cp "$vpx/vpx/"*.h "$out/include/vpx/"
