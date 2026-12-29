// The part of FFmpeg that makes a poster: one demuxer, one decoder and a scaler.
//
// Only this file knows the layout of FFmpeg's structs, from the headers it is
// compiled with. The libraries are opened by name when the first video is read,
// so the app starts without them. The names carry the major version of those
// headers, because a struct may look different in any other.
//
// A handle is used by one thread at a time. Nothing here keeps a path, and no
// file is opened: all bytes come through the callbacks of `VmInput`.

#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdint.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/avstring.h>
#include <libavutil/dict.h>
#include <libavutil/frame.h>
#include <libavutil/log.h>
#include <libavutil/mathematics.h>
#include <libavutil/mem.h>
#include <libavutil/pixdesc.h>
#include <libswscale/swscale.h>

enum {
    VM_OK = 0,
    // No more packets, or no frame before the next packet.
    VM_END = 1,
    // Going there would mean to read everything in front of it.
    VM_NO_INDEX = 2,
    VM_CORRUPT = -1,
    VM_UNSUPPORTED = -2,
    VM_TOO_LARGE = -3,
};

// What the functions of `VmInput` get and return is described in input.rs.
typedef struct VmInput {
    void *of;
    int (*read)(void *of, uint8_t *bytes, int size);
    int64_t (*seek)(void *of, int64_t offset, int whence);
    int (*stop)(void *of);
} VmInput;

// Mirrored in ffi.rs.
typedef struct VmInfo {
    // Zero or less when the file does not say.
    int64_t duration_ns;
    double frame_rate;
    // Memory of one decoded frame.
    int64_t frame_bytes;
    // Without what the decoder and the container crop.
    int32_t width, height;
    int32_t coded_width, coded_height;
    // Of one pixel. Zero when the file does not say.
    int32_t shape_width, shape_height;
    // The first two columns of the display matrix.
    int32_t matrix[4];
    // Place in `codecs`.
    int32_t codec;
    // Numbers of ISO/IEC 23091-2, where 2 stands for unknown.
    int32_t primaries, transfer, colors;
    int32_t full_range;
    // Most frames that a later one may refer to. Only H.264 says so.
    int32_t references;
} VmInfo;

typedef struct VmPacket {
    int64_t time_ns;
    int32_t is_key;
    // Cut away by an edit. The decoder needs it and does not give it back.
    int32_t is_hidden;
} VmPacket;

typedef struct VmVideo {
    VmInput in;
    AVFormatContext *format;
    AVIOContext *io;
    AVStream *stream;
    AVCodecContext *decoder;
    AVPacket *packet;
    AVFrame *frame;
    AVFrame *scaled;
    struct SwsContext *scaler;
    // What `scaler` was made for.
    int from_width, from_height, from_format;
    // Left, top, right and bottom of what the container crops.
    int crop[4];
    int packets;
    // The packet that `vm_open` read has not been handed out yet.
    int is_first;
    int is_indexed;
} VmVideo;

// Most packets that one handle reads. Tiny ones cost neither reads nor frames.
#define MAX_PACKETS 20000
// Keyframes that `vm_open` tries if the first packet is of no use.
#define MORE_STARTS 4
// Most bytes that it reads to find them where there is no index yet, half of what a
// probe may read.
#define MAX_SKIPPED ((int64_t)32 << 20)
// Most frames in a row that an edit cut away for which FFmpeg may search. It passes
// all of them again for each of them, and nobody can stop it meanwhile. Usual are those
// up to the next keyframe or two. Where so many follow, there is no keyframe near.
#define MAX_CUT 10000
// Far more than the largest frame takes. Without this, a few bytes in a file can
// ask for an index of 2 GiB.
#define MAX_BLOCK ((size_t)256 << 20)

#define FUNCTIONS(X)                                                           \
    X(util, av_dict_free)                                                      \
    X(util, av_dict_get)                                                       \
    X(util, av_dict_set)                                                       \
    X(util, av_frame_alloc)                                                    \
    X(util, av_frame_apply_cropping)                                           \
    X(util, av_frame_free)                                                     \
    X(util, av_frame_get_buffer)                                               \
    X(util, av_frame_unref)                                                    \
    X(util, av_free)                                                           \
    X(util, av_freep)                                                          \
    X(util, av_log_set_level)                                                  \
    X(util, av_malloc)                                                         \
    X(util, av_mallocz)                                                        \
    X(util, av_max_alloc)                                                      \
    X(util, av_pix_fmt_desc_get)                                               \
    X(util, av_rescale_q)                                                      \
    X(codec, av_packet_alloc)                                                  \
    X(codec, av_packet_free)                                                   \
    X(codec, av_packet_side_data_get)                                          \
    X(codec, av_packet_unref)                                                  \
    X(codec, avcodec_alloc_context3)                                           \
    X(codec, avcodec_find_decoder_by_name)                                     \
    X(codec, avcodec_flush_buffers)                                            \
    X(codec, avcodec_free_context)                                             \
    X(codec, avcodec_open2)                                                    \
    X(codec, avcodec_parameters_to_context)                                    \
    X(codec, avcodec_receive_frame)                                            \
    X(codec, avcodec_send_packet)                                              \
    X(format, av_find_input_format)                                            \
    X(format, av_read_frame)                                                   \
    X(format, av_seek_frame)                                                   \
    X(format, avformat_alloc_context)                                          \
    X(format, avformat_close_input)                                            \
    X(format, avformat_index_get_entries_count)                                \
    X(format, avformat_index_get_entry)                                        \
    X(format, avformat_open_input)                                             \
    X(format, avio_alloc_context)                                              \
    X(format, avio_context_free)                                               \
    X(scale, sws_freeContext)                                                  \
    X(scale, sws_getCoefficients)                                              \
    X(scale, sws_getContext)                                                   \
    X(scale, sws_scale)                                                        \
    X(scale, sws_setColorspaceDetails)

#define DECLARE(library, name) static __typeof__(name) *p_##name;
FUNCTIONS(DECLARE)

// Call it once. Returns NULL, or the name of the library that is missing or not
// the one of the headers.
const char *vm_load(void) {
    static const char util_name[] =
        "libavutil.so." AV_STRINGIFY(LIBAVUTIL_VERSION_MAJOR);
    static const char codec_name[] =
        "libavcodec.so." AV_STRINGIFY(LIBAVCODEC_VERSION_MAJOR);
    static const char format_name[] =
        "libavformat.so." AV_STRINGIFY(LIBAVFORMAT_VERSION_MAJOR);
    static const char scale_name[] =
        "libswscale.so." AV_STRINGIFY(LIBSWSCALE_VERSION_MAJOR);
    void *library;
#define OPEN(name)                                                             \
    void *name = dlopen(name##_name, RTLD_NOW | RTLD_LOCAL);                   \
    if (!name)                                                                 \
        return name##_name;
    OPEN(util)
    OPEN(codec)
    OPEN(format)
    OPEN(scale)
#define FIND(from, name)                                                       \
    library = from;                                                            \
    p_##name = (__typeof__(p_##name))dlsym(library, #name);                    \
    if (!p_##name)                                                             \
        return from##_name;
    FUNCTIONS(FIND)
    // Messages can quote what is in a file.
    p_av_log_set_level(AV_LOG_QUIET);
    p_av_max_alloc(MAX_BLOCK);
    return NULL;
}

size_t vm_info_size(void) { return sizeof(VmInfo); }

static int code(int error) {
    switch (error) {
    case AVERROR_EOF:
        return VM_END;
    case AVERROR(ENOMEM):
        return VM_TOO_LARGE;
    case AVERROR(ENOSYS):
    case AVERROR_PATCHWELCOME:
    case AVERROR_DECODER_NOT_FOUND:
        return VM_UNSUPPORTED;
    default:
        return error < 0 ? VM_CORRUPT : VM_OK;
    }
}

static const struct {
    enum AVCodecID id;
    const char *name;
    // Finds out what a picture looks like without decoding it.
    int can_skip;
} codecs[] = {
    {AV_CODEC_ID_H264, "h264", 1},    {AV_CODEC_ID_HEVC, "hevc", 1},
    {AV_CODEC_ID_AV1, "libdav1d", 0}, {AV_CODEC_ID_VP9, "vp9", 0},
    {AV_CODEC_ID_VP8, "vp8", 0},      {AV_CODEC_ID_PRORES, "prores", 0},
};

// A film can name other files, for its sound or the whole picture.
static int refuse(AVFormatContext *format, AVIOContext **io, const char *url,
                  int flags, AVDictionary **options) {
    (void)format, (void)io, (void)url, (void)flags, (void)options;
    return AVERROR(EPERM);
}

static int64_t nanoseconds(int64_t time, AVRational unit) {
    return p_av_rescale_q(time, unit, (AVRational){1, 1000000000});
}

static const AVPacketSideData *side_data(const VmVideo *v,
                                         enum AVPacketSideDataType type) {
    const AVCodecParameters *is = v->stream->codecpar;
    return p_av_packet_side_data_get(is->coded_side_data,
                                     is->nb_coded_side_data, type);
}

static int is_protected(const VmVideo *v) {
    const AVPacket *packet = v->packet;
    return v->stream->codecpar->codec_tag == MKTAG('e', 'n', 'c', 'v') ||
           side_data(v, AV_PKT_DATA_ENCRYPTION_INIT_INFO) ||
           p_av_dict_get(v->stream->metadata, "enc_key_id", NULL, 0) ||
           p_av_packet_side_data_get(packet->side_data, packet->side_data_elems,
                                     AV_PKT_DATA_ENCRYPTION_INFO);
}

static int next(VmVideo *v) {
    for (;;) {
        p_av_packet_unref(v->packet);
        int read = p_av_read_frame(v->format, v->packet);
        if (read < 0)
            return code(read);
        if (++v->packets > MAX_PACKETS)
            return VM_TOO_LARGE;
        // An empty one would tell the decoder that the film is over.
        if (v->packet->stream_index != v->stream->index || !v->packet->size)
            continue;
        return v->packet->flags & AV_PKT_FLAG_CORRUPT ? VM_CORRUPT : VM_OK;
    }
}

static int is_matroska(const VmVideo *v) {
    return !strncmp(v->format->iformat->name, "matroska", 8);
}

// Goes on to the next keyframe, if it begins before `end`.
static int next_key(VmVideo *v, int64_t end) {
    int result;
    // That of MP4 leaves the others out without reading them. That of Matroska has
    // to read them, and would not come back before it has a keyframe.
    v->stream->discard = is_matroska(v) ? AVDISCARD_DEFAULT : AVDISCARD_NONKEY;
    do
        result = next(v);
    while (!result && !(v->packet->flags & AV_PKT_FLAG_KEY) && v->io->pos < end);
    v->stream->discard = AVDISCARD_DEFAULT;
    return result ? result : v->packet->flags & AV_PKT_FLAG_KEY ? VM_OK : VM_END;
}

static int is_known(const AVCodecContext *decoder) {
    return decoder->pix_fmt != AV_PIX_FMT_NONE && decoder->width > 0 &&
           decoder->height > 0;
}

// Makes the decoder read the headers in the first packet.
static int look(VmVideo *v, int can_skip) {
    AVCodecContext *decoder = v->decoder;
    int flags = v->packet->flags, result = VM_OK;
    v->packet->flags &= ~AV_PKT_FLAG_DISCARD;
    if (can_skip) {
        decoder->skip_frame = AVDISCARD_ALL;
        if (p_avcodec_send_packet(decoder, v->packet) >= 0)
            p_avcodec_receive_frame(decoder, v->frame);
        decoder->skip_frame = AVDISCARD_DEFAULT;
        p_avcodec_flush_buffers(decoder);
    }
    if (!can_skip || !is_known(decoder)) {
        result = p_avcodec_send_packet(decoder, v->packet);
        if (result >= 0)
            result = p_avcodec_send_packet(decoder, NULL);
        if (result >= 0)
            result = p_avcodec_receive_frame(decoder, v->frame);
        // Not every packet has a frame.
        result = result == AVERROR_EOF ? VM_OK : code(result);
        p_avcodec_flush_buffers(decoder);
    }
    p_av_frame_unref(v->frame);
    v->packet->flags = flags;
    return result ? result : is_known(decoder) ? VM_OK : VM_CORRUPT;
}

static int64_t frame_bytes(const AVCodecContext *decoder) {
    const AVPixFmtDescriptor *is = p_av_pix_fmt_desc_get(decoder->pix_fmt);
    int64_t bytes = 0;
    int64_t width = FFMAX(decoder->coded_width, decoder->width);
    int64_t height = FFMAX(decoder->coded_height, decoder->height);
    for (int i = 0; is && i < is->nb_components; i++) {
        int is_color = i == 1 || i == 2;
        int64_t across = width >> (is_color ? is->log2_chroma_w : 0);
        int64_t down = height >> (is_color ? is->log2_chroma_h : 0);
        bytes += across * down * ((is->comp[i].depth + 7) / 8);
    }
    return bytes;
}

static void describe(VmVideo *v, VmInfo *info) {
    const AVCodecContext *decoder = v->decoder;
    const AVCodecParameters *is = v->stream->codecpar;
    const AVStream *stream = v->stream;
    info->width = decoder->width;
    info->height = decoder->height;
    info->coded_width = FFMAX(decoder->coded_width, decoder->width);
    info->coded_height = FFMAX(decoder->coded_height, decoder->height);
    info->frame_bytes = frame_bytes(decoder);
    info->references = decoder->codec_id == AV_CODEC_ID_H264 ? decoder->refs : 0;
#if LIBAVCODEC_VERSION_INT >= AV_VERSION_INT(61, 10, 100)
    const AVPacketSideData *crop = side_data(v, AV_PKT_DATA_FRAME_CROPPING);
    if (crop && crop->size >= 4 * sizeof(uint32_t)) {
        // Top, bottom, left and right.
        uint32_t by[4];
        memcpy(by, crop->data, sizeof(by));
        uint64_t across = (uint64_t)by[2] + by[3], down = (uint64_t)by[0] + by[1];
        if (across < (uint64_t)info->width && down < (uint64_t)info->height) {
            v->crop[0] = by[2], v->crop[1] = by[0];
            v->crop[2] = by[3], v->crop[3] = by[1];
            info->width -= across;
            info->height -= down;
        }
    }
#endif
    AVRational shape = stream->sample_aspect_ratio;
    int is_said = shape.num > 0 && shape.den > 0;
#if LIBAVFORMAT_VERSION_INT < AV_VERSION_INT(61, 7, 100)
    // Before FFmpeg 7.1, pixels are also square in a Matroska file that says nothing.
    if (shape.num == shape.den && decoder->sample_aspect_ratio.num > 0 &&
        is_matroska(v))
        is_said = 0;
#endif
    if (!is_said)
        shape = decoder->sample_aspect_ratio;
    info->shape_width = shape.num;
    info->shape_height = shape.den;
    const AVPacketSideData *turn = side_data(v, AV_PKT_DATA_DISPLAYMATRIX);
    info->matrix[0] = info->matrix[3] = 1;
    if (turn && turn->size >= 9 * sizeof(int32_t)) {
        int32_t matrix[9];
        memcpy(matrix, turn->data, sizeof(matrix));
        info->matrix[0] = matrix[0], info->matrix[1] = matrix[1];
        info->matrix[2] = matrix[3], info->matrix[3] = matrix[4];
    }
    // The stream knows better than the container.
#define EITHER(field, unknown)                                                 \
    (decoder->field != unknown && decoder->field ? decoder->field : is->field)
    info->primaries = EITHER(color_primaries, AVCOL_PRI_UNSPECIFIED);
    info->transfer = EITHER(color_trc, AVCOL_TRC_UNSPECIFIED);
    info->colors = decoder->colorspace != AVCOL_SPC_UNSPECIFIED
                       ? decoder->colorspace
                       : is->color_space;
    enum AVColorRange range = decoder->color_range != AVCOL_RANGE_UNSPECIFIED
                                  ? decoder->color_range
                                  : is->color_range;
    info->full_range = range == AVCOL_RANGE_JPEG;
    switch (decoder->pix_fmt) {
    case AV_PIX_FMT_YUVJ420P:
    case AV_PIX_FMT_YUVJ422P:
    case AV_PIX_FMT_YUVJ444P:
    case AV_PIX_FMT_YUVJ440P:
        info->full_range = 1;
    default:
        break;
    }
    if (stream->duration != AV_NOPTS_VALUE && stream->duration > 0)
        info->duration_ns = nanoseconds(stream->duration, stream->time_base);
    else if (v->format->duration != AV_NOPTS_VALUE)
        info->duration_ns =
            nanoseconds(v->format->duration, (AVRational){1, AV_TIME_BASE});
    AVRational rate = stream->avg_frame_rate;
    if (rate.num <= 0 || rate.den <= 0)
        rate = stream->r_frame_rate;
    if (rate.num > 0 && rate.den > 0)
        info->frame_rate = av_q2d(rate);
}

void vm_close(VmVideo *v) {
    if (!v)
        return;
    p_sws_freeContext(v->scaler);
    p_av_frame_free(&v->scaled);
    p_av_frame_free(&v->frame);
    p_av_packet_free(&v->packet);
    p_avcodec_free_context(&v->decoder);
    p_avformat_close_input(&v->format);
    // FFmpeg leaves this to those who made it, and may have replaced the buffer.
    if (v->io)
        p_av_freep(&v->io->buffer);
    p_avio_context_free(&v->io);
    p_av_free(v);
}

static int start(VmVideo *v, const char *name, int64_t max_pixels, int threads,
                 int keep_cut, VmInfo *info) {
    // FFmpeg fills all of it after every jump, also for the few bytes that say where the
    // next part of a film is. Frames do not go through it. outline.rs counts on this size.
    enum { BUFFER = 4 << 10 };
    const AVInputFormat *kind = p_av_find_input_format(name);
    if (!kind)
        return VM_UNSUPPORTED;
    v->packet = p_av_packet_alloc();
    v->frame = p_av_frame_alloc();
    v->format = p_avformat_alloc_context();
    uint8_t *buffer = p_av_malloc(BUFFER);
    if (buffer)
        v->io = p_avio_alloc_context(buffer, BUFFER, 0, v->in.of, v->in.read,
                                     NULL, v->in.seek);
    if (!v->io)
        p_av_free(buffer);
    if (!v->io || !v->packet || !v->frame || !v->format)
        return VM_TOO_LARGE;
    v->format->pb = v->io;
    v->format->interrupt_callback = (AVIOInterruptCB){v->in.stop, v->in.of};
    v->format->io_open = refuse;
    // Packets are whole frames in both containers.
    v->format->flags |= AVFMT_FLAG_NOPARSE;
    // outline.rs hides all others. A few hundred bytes can claim a track with an index
    // of hundreds of MiB, so none may slip through.
    if (!strcmp(name, "mov"))
        v->format->max_streams = 1;

    AVDictionary *options = NULL;
    if (keep_cut)
        p_av_dict_set(&options, "advanced_editlist", "0", 0);
    // This frees and clears `format` if it fails. Streams are not probed any
    // further: that would decode sound, and read until every stream had a packet.
    int opened = p_avformat_open_input(&v->format, "", kind, &options);
    p_av_dict_free(&options);
    if (opened < 0)
        return opened == AVERROR_EOF ? VM_CORRUPT : code(opened);
    for (unsigned i = 0; i < v->format->nb_streams; i++) {
        AVStream *stream = v->format->streams[i];
        if (!v->stream &&
            stream->codecpar->codec_type == AVMEDIA_TYPE_VIDEO &&
            !(stream->disposition & AV_DISPOSITION_ATTACHED_PIC))
            v->stream = stream;
        else
            stream->discard = AVDISCARD_ALL;
    }
    if (!v->stream)
        return v->format->nb_streams ? VM_UNSUPPORTED : VM_CORRUPT;

    const AVCodecParameters *is = v->stream->codecpar;
    size_t codec = 0;
    while (codec < FF_ARRAY_ELEMS(codecs) && codecs[codec].id != is->codec_id)
        codec++;
    if (codec == FF_ARRAY_ELEMS(codecs))
        return VM_UNSUPPORTED;
    info->codec = codec;
    const AVCodec *with = p_avcodec_find_decoder_by_name(codecs[codec].name);
    if (!with)
        return VM_UNSUPPORTED;
    if ((int64_t)is->width * is->height > max_pixels)
        return VM_TOO_LARGE;
    v->decoder = p_avcodec_alloc_context3(with);
    if (!v->decoder)
        return VM_TOO_LARGE;
    int result = p_avcodec_parameters_to_context(v->decoder, is);
    v->decoder->thread_count = threads;
    v->decoder->max_pixels = max_pixels;
    v->decoder->pkt_timebase = v->stream->time_base;
    // An encrypted film has nothing that a decoder could open.
    if (is_protected(v))
        return VM_UNSUPPORTED;
    if (result >= 0)
        result = p_avcodec_open2(v->decoder, with, NULL);
    if (result < 0)
        return code(result);

    v->io->eof_reached = 0;
    result = next(v);
    // One without a single frame was cut off, and so was one whose first frame would
    // be behind the end. If nobody even looked for it, it is in another file.
    if (result == VM_END)
        return p_avformat_index_get_entries_count(v->stream) > 0 &&
                       !v->io->eof_reached
                   ? VM_UNSUPPORTED
                   : VM_CORRUPT;
    if (result)
        return result;
    if (is_protected(v))
        return VM_UNSUPPORTED;
    v->is_first = 1;
    result = look(v, codecs[codec].can_skip);
    // A film can begin between two keyframes, and damage at its start does not spoil
    // the rest. It is described from a later keyframe on then.
    int64_t end = v->io->pos + MAX_SKIPPED;
    for (int more = 0; result == VM_CORRUPT && more < MORE_STARTS; more++) {
        if (next_key(v, end))
            break;
        result = look(v, codecs[codec].can_skip);
    }
    if (result)
        return result == VM_END ? VM_CORRUPT : result;
    describe(v, info);
    return (int64_t)info->coded_width * info->coded_height > max_pixels
               ? VM_TOO_LARGE
               : VM_OK;
}

// Opens the first video of a file and reads as far as its first packet. `in` is
// copied, and what it points to has to outlive the handle. `keep_cut` shows what
// an edit cut away, at times before zero.
int vm_open(const VmInput *in, const char *format, int64_t max_pixels,
            int threads, int keep_cut, VmVideo **out, VmInfo *info) {
    memset(info, 0, sizeof(*info));
    VmVideo *v = p_av_mallocz(sizeof(*v));
    if (!v)
        return VM_TOO_LARGE;
    v->in = *in;
    int result = start(v, format, max_pixels, threads, keep_cut, info);
    if (result) {
        vm_close(v);
        v = NULL;
    }
    *out = v;
    return result;
}

// Whether a search in the index ends soon.
static int is_searchable(AVStream *stream) {
    int entries = p_avformat_index_get_entries_count(stream);
    for (int i = 0, cut = 0; i < entries; i++) {
        const AVIndexEntry *entry = p_avformat_index_get_entry(stream, i);
        cut = entry && entry->flags & AVINDEX_DISCARD_FRAME ? cut + 1 : 0;
        if (cut > MAX_CUT)
            return 0;
    }
    return 1;
}

// Makes the next packet the last keyframe at this time after the start, or before.
int vm_seek(VmVideo *v, int64_t after_ns) {
    AVStream *stream = v->stream;
    int index = stream->index;
    int64_t begin =
        stream->start_time == AV_NOPTS_VALUE ? 0 : stream->start_time;
    int64_t time = begin + p_av_rescale_q(after_ns, (AVRational){1, 1000000000},
                                          stream->time_base);
    // Behind the last entry of its index, the demuxer of Matroska reads all of the
    // film to go on. That of MP4 has every frame in its index, or finds the part of
    // the film by a list and then has the frames of that part.
    int result = VM_OK;
    v->is_first = 0;
    if (!is_searchable(stream))
        return VM_NO_INDEX;
    if (!is_matroska(v)) {
        // This may read a part of the film and search in it at once. input.rs has to see
        // all of that part first, so nothing may be left from earlier reads.
        v->io->buf_ptr = v->io->buf_end = v->io->buffer;
        result = code(p_av_seek_frame(v->format, index, time,
                                      AVSEEK_FLAG_BACKWARD));
    } else if (!v->is_indexed)
        // Reads the index, which may be at the end of the file.
        p_av_seek_frame(v->format, index, begin, AVSEEK_FLAG_BACKWARD);
    v->is_indexed = 1;
    int entries = p_avformat_index_get_entries_count(stream);
    const AVIndexEntry *last = p_avformat_index_get_entry(stream, entries - 1);
    if (result)
        return result;
    if (!last || last->timestamp <= time)
        return VM_NO_INDEX;
    if (is_matroska(v))
        result = code(p_av_seek_frame(v->format, index, time,
                                      AVSEEK_FLAG_BACKWARD));
    return result;
}

// Goes on to the next packet of the video in the order of the file.
int vm_packet(VmVideo *v, int only_keys, VmPacket *out) {
    v->stream->discard = only_keys ? AVDISCARD_NONKEY : AVDISCARD_DEFAULT;
    int result = v->is_first ? VM_OK : next(v);
    v->is_first = 0;
    if (result)
        return result;
    const AVPacket *packet = v->packet;
    int64_t time = packet->pts != AV_NOPTS_VALUE ? packet->pts : packet->dts;
    out->time_ns = time == AV_NOPTS_VALUE
                       ? INT64_MIN
                       : nanoseconds(time, v->stream->time_base);
    out->is_key = !!(packet->flags & AV_PKT_FLAG_KEY);
    out->is_hidden = !!(packet->flags & AV_PKT_FLAG_DISCARD);
    return VM_OK;
}

// Decodes the packet. With `alone` nothing refers to it and it refers to nothing,
// so its frame comes at once.
int vm_send(VmVideo *v, int alone) {
    if (alone)
        p_avcodec_flush_buffers(v->decoder);
    int sent = p_avcodec_send_packet(v->decoder, v->packet);
    if (sent >= 0 && alone)
        sent = p_avcodec_send_packet(v->decoder, NULL);
    return sent == AVERROR_EOF ? VM_CORRUPT : code(sent);
}

// Makes the decoder give back the frames that it holds.
int vm_drain(VmVideo *v) {
    int sent = p_avcodec_send_packet(v->decoder, NULL);
    return sent == AVERROR_EOF ? VM_OK : code(sent);
}

static int crop(const VmVideo *v, AVFrame *frame) {
    const int *by = v->crop;
    if (!(by[0] | by[1] | by[2] | by[3]) || frame->width != v->decoder->width ||
        frame->height != v->decoder->height)
        return VM_OK;
    frame->crop_left += by[0];
    frame->crop_top += by[1];
    frame->crop_right += by[2];
    frame->crop_bottom += by[3];
    return code(p_av_frame_apply_cropping(frame, AV_FRAME_CROP_UNALIGNED));
}

// The next frame in the order in which they are shown.
int vm_frame(VmVideo *v, int64_t *time_ns) {
    AVFrame *frame = v->frame;
    int got = p_avcodec_receive_frame(v->decoder, frame);
    if (got == AVERROR(EAGAIN))
        return VM_END;
    if (got < 0)
        return code(got);
    if (frame->decode_error_flags || frame->flags & AV_FRAME_FLAG_CORRUPT)
        return VM_CORRUPT;
    // Some streams say so only in front of a picture.
    if (frame->color_trc == AVCOL_TRC_SMPTE2084 ||
        frame->color_trc == AVCOL_TRC_ARIB_STD_B67)
        return VM_UNSUPPORTED;
    *time_ns = frame->best_effort_timestamp == AV_NOPTS_VALUE
                   ? INT64_MIN
                   : nanoseconds(frame->best_effort_timestamp,
                                 v->stream->time_base);
    return crop(v, frame);
}

static enum AVPixelFormat plain(enum AVPixelFormat format) {
    // The range is said elsewhere.
    switch (format) {
    case AV_PIX_FMT_YUVJ420P:
        return AV_PIX_FMT_YUV420P;
    case AV_PIX_FMT_YUVJ422P:
        return AV_PIX_FMT_YUV422P;
    case AV_PIX_FMT_YUVJ444P:
        return AV_PIX_FMT_YUV444P;
    case AV_PIX_FMT_YUVJ440P:
        return AV_PIX_FMT_YUV440P;
    default:
        return format;
    }
}

// Scales the frame of the last `vm_frame` to `width` x `height`, which must be
// the same in every call, as BGRA in the primaries and with the curve of the
// video. The rows belong to the handle until the next call.
int vm_picture(VmVideo *v, int width, int height, int colors, int full_range,
               const uint8_t **rows, int *stride) {
    AVFrame *from = v->frame, *to = v->scaled;
    if (!to) {
        to = v->scaled = p_av_frame_alloc();
        if (!to)
            return VM_TOO_LARGE;
        to->width = width;
        to->height = height;
        to->format = AV_PIX_FMT_BGRA;
        // The scaler writes behind the end of narrow rows.
        int made = p_av_frame_get_buffer(to, 64);
        if (made < 0) {
            p_av_frame_free(&v->scaled);
            return code(made);
        }
    }
    if (to->width != width || to->height != height)
        return VM_UNSUPPORTED;
    if (!v->scaler || v->from_width != from->width ||
        v->from_height != from->height || v->from_format != from->format) {
        p_sws_freeContext(v->scaler);
        v->from_width = from->width;
        v->from_height = from->height;
        v->from_format = from->format;
        v->scaler = p_sws_getContext(
            from->width, from->height, plain(from->format), width, height,
            AV_PIX_FMT_BGRA,
            SWS_AREA | SWS_ACCURATE_RND | SWS_FULL_CHR_H_INT, NULL, NULL, NULL);
        if (!v->scaler)
            return VM_UNSUPPORTED;
        // The scaler turns RGB into YUV and back. This would set the matrix of the way
        // back alone.
        const AVPixFmtDescriptor *is = p_av_pix_fmt_desc_get(from->format);
        if (is && !(is->flags & AV_PIX_FMT_FLAG_RGB))
            p_sws_setColorspaceDetails(
                v->scaler, p_sws_getCoefficients(colors), full_range,
                p_sws_getCoefficients(SWS_CS_DEFAULT), 1, 0, 1 << 16, 1 << 16);
    }
    int made = p_sws_scale(v->scaler, (const uint8_t *const *)from->data,
                           from->linesize, 0, from->height, to->data,
                           to->linesize);
    if (made < 0)
        return code(made);
    *rows = to->data[0];
    *stride = to->linesize[0];
    return VM_OK;
}
