/*
 * kbdec: the player's only window into FFmpeg, so the Rust side needs no FFmpeg
 * bindings. One thread calls kb_read (demux and audio), another the kb_video_ calls.
 */
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavcodec/bsf.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavformat/avformat.h>
#include <libavutil/hdr_dynamic_metadata.h>
#include <libavutil/hwcontext.h>
#include <libavutil/mastering_display_metadata.h>
#include <libswresample/swresample.h>

#define KB_API /* linked into the exe */
#define IO_BUFFER 65536
#define OUT_RATE 48000
#define VIDEO_PID 0x1011 /* the primary video stream */
/* Every audio track's packets are kept this long, past the player's read-ahead. */
#define BACKLOG_US 4000000
#define BACKLOG_MAX 16384 /* packets: LPCM comes 200 a second per track */

/* Fills buf with up to size bytes; 0 at the end, negative at a jump to a new clip. */
typedef int (*kb_read_fn)(void *opaque, uint8_t *buf, int size);

/* Frame layouts the window can draw (KbVideoFrame.layout). */
enum { KB_I420, KB_I420_10, KB_NV12, KB_P010 };

typedef struct KbVideoFrame {
    int width, height;
    int layout;     /* KB_I420 (8-bit Y, U, V planes), KB_I420_10 (same, 16-bit samples
                       with 10 bits in the low bits), KB_NV12 (Y, then U and V
                       interleaved), KB_P010 (same, 10 bits in the high bits); -1 others */
    int colorspace; /* enum AVColorSpace: H.273 matrix coefficients */
    int transfer;   /* enum AVColorTransferCharacteristic: H.273; 16 is PQ (HDR10) */
    const uint8_t *planes[3];
    int strides[3];
    int64_t pts_us; /* INT64_MIN when unknown */
    int chroma_location; /* enum AVChromaLocation: where the U and V samples sit */
    const char *codec;   /* FFmpeg's names, e.g. "hevc" and "Main 10" (profile may be */
    const char *profile; /* NULL); static strings */
    int sar_num, sar_den; /* the pixels' shape (SD: 10:11 for 4:3, 40:33 for 16:9); 0:1 unknown */
    int interlaced;       /* coded as: 0 progressive, 1 top field first, 2 bottom field
                             first (handed out deinterlaced, a picture per field) */
    int gpu;              /* decoded on the GPU (D3D11VA) */
    int scene_nits;       /* HDR10+: the brightest light in this frame's scene, nits; 0 none */
    int content_nits;     /* HDR10: the film's brightest pixel (MaxCLL), else the mastering
                             screen's peak, nits; 0 none */
    int primaries;        /* enum AVColorPrimaries: H.273; 9 is BT.2020 */
} KbVideoFrame;

/* Decoded audio: 48 kHz, interleaved 16-bit, in kb_open's channels. */
typedef struct KbAudio {
    const int16_t *samples;
    int frames;
    int64_t pts_us; /* INT64_MIN when unknown */
    const char *codec, *profile; /* what was decoded, as in KbVideoFrame */
    int channels, rate;          /* ...and its channels and sample rate before the mix */
} KbAudio;

/* One PES of a subtitle stream, undecoded (the player parses PG itself). */
typedef struct KbData {
    const uint8_t *data;
    int size;
    int64_t pts_us; /* INT64_MIN when unknown */
} KbData;

typedef struct KbDecoder {
    kb_read_fn read;
    void *opaque;
    AVIOContext *io;
    AVFormatContext *fmt;
    int jumped; /* the read callback hit a jump; the demuxer sees it as end of stream */
    AVPacket *pkt;
    AVPacket *sub_pkt; /* the subtitle packet kb_read handed out last */

    AVRational video_time_base;  /* the stream's (MPEG-TS: 1/90000) */
    /* The video's codec parameters: as of the newest packet, and as the decoder opened. */
    AVBufferRef *video_par, *decoding_par;
    AVCodecContext *video;
    AVFrame *video_frame;
    AVFrame *video_copy; /* a hardware-decoded frame, copied back to memory */
    AVBSFContext *extract; /* while a VC-1 clip's decoder waits for its sequence header */

    /* The deinterlacer, from the first interlaced frame until the next flush: bwdif, or
     * for telecined film fieldmatch and decimate. */
    AVFilterGraph *graph;
    AVFilterContext *src, *sink;
    int graph_w, graph_h, graph_format, graph_film;
    AVFrame *planar;       /* an NV12 or P010 frame as planar, which the filters take */
    AVFrame *deinterlaced; /* the frame out of the sink handed out last */
    AVFrame *waiting;      /* the frame for a new graph, while the old one drains */

    /* idet beside it, telling telecined film from video by its repeated fields. */
    AVFilterGraph *detect;
    AVFilterContext *detect_src, *detect_sink;
    int detect_w, detect_h, detect_format;
    AVFrame *detected;
    uint32_t repeats; /* a bit per frame of the last 32, newest lowest: a field was repeated */
    int film;

    AVCodecContext *audio;
    AVFrame *audio_frame;
    SwrContext *swr;
    AVChannelLayout swr_layout;
    int swr_format, swr_rate;
    int16_t *pcm;
    int pcm_frames; /* capacity */
    int channels;   /* what audio is mixed to: 2, 6 (5.1) or 8 (7.1) */

    int64_t video_bytes, audio_bytes; /* read so far: the video, and the audio PID's */

    AVPacket *backlog[BACKLOG_MAX]; /* a ring of every audio track's newest packets */
    int backlog_head, backlog_len;
    int replay; /* backlog packets still to go through after kb_audio_switch */
} KbDecoder;

static int io_read(void *opaque, uint8_t *buf, int size)
{
    KbDecoder *d = opaque;
    /* Stay at "end" until kb_read has flushed, or avio_feof() reads on into the new clip. */
    if (d->jumped)
        return AVERROR_EOF;
    int n = d->read(d->opaque, buf, size);
    if (n < 0)
        d->jumped = 1;
    return n > 0 ? n : AVERROR_EOF;
}

static int64_t to_us(int64_t ts, AVRational time_base)
{
    return ts == AV_NOPTS_VALUE ? INT64_MIN : av_rescale_q(ts, time_base, AV_TIME_BASE_Q);
}

/* kbluray.conf's hwdec= and deinterlace=, for decoders opened after. */
static int use_gpu = 1, use_deinterlacer = 1;

/* fieldmatch warns of each frame it leaves to the deinterlacer: routine in telecined film. */
static void log_line(void *ptr, int level, const char *fmt, va_list vl)
{
    const AVClass *class = ptr ? *(const AVClass **)ptr : NULL;
    if (level == AV_LOG_WARNING && class && class->item_name && !strcmp(class->item_name(ptr), "fieldmatch"))
        level = AV_LOG_VERBOSE;
    av_log_default_callback(ptr, level, fmt, vl);
}

KB_API void kb_options(int gpu, int deinterlace)
{
    use_gpu = gpu;
    use_deinterlacer = deinterlace;
    av_log_set_callback(log_line);
}

KB_API void kb_close(KbDecoder *d)
{
    if (!d)
        return;
    for (int i = 0; i < d->backlog_len; i++)
        av_packet_free(&d->backlog[(d->backlog_head + i) % BACKLOG_MAX]);
    avcodec_free_context(&d->video);
    av_bsf_free(&d->extract);
    av_buffer_unref(&d->video_par);
    av_buffer_unref(&d->decoding_par);
    avcodec_free_context(&d->audio);
    swr_free(&d->swr);
    av_channel_layout_uninit(&d->swr_layout);
    av_freep(&d->pcm);
    avformat_close_input(&d->fmt); /* leaves our custom io alone */
    if (d->io)
        av_freep(&d->io->buffer);
    avio_context_free(&d->io);
    av_packet_free(&d->pkt);
    av_packet_free(&d->sub_pkt);
    av_frame_free(&d->video_frame);
    av_frame_free(&d->video_copy);
    avfilter_graph_free(&d->graph);
    avfilter_graph_free(&d->detect);
    av_frame_free(&d->planar);
    av_frame_free(&d->deinterlaced);
    av_frame_free(&d->detected);
    av_frame_free(&d->audio_frame);
    av_free(d);
}

/* Prefers decoding on the GPU; otherwise FFmpeg's pick, a software format. */
static enum AVPixelFormat pick_format(AVCodecContext *c, const enum AVPixelFormat *formats)
{
    for (const enum AVPixelFormat *f = formats; *f != AV_PIX_FMT_NONE; f++)
        if (*f == AV_PIX_FMT_D3D11)
            return *f;
    return avcodec_default_get_format(c, formats);
}

static int layout_of(int format)
{
    switch (format) {
    case AV_PIX_FMT_YUV420P:
    case AV_PIX_FMT_YUVJ420P: return KB_I420;
    case AV_PIX_FMT_YUV420P10LE: return KB_I420_10;
    case AV_PIX_FMT_NV12: return KB_NV12;
    case AV_PIX_FMT_P010LE: return KB_P010;
    default: return -1;
    }
}

/* (Re)opens the video decoder for `par`: discs switch codecs from clip to clip. */
static int open_video(KbDecoder *d, const AVCodecParameters *par)
{
    const AVCodec *codec = avcodec_find_decoder(par->codec_id);
    avcodec_free_context(&d->video);
    av_bsf_free(&d->extract);
    /* VC-1 opens only with its sequence header: for a later clip, wait for it in the
     * packets (sent before every keyframe). */
    if (par->codec_id == AV_CODEC_ID_VC1 && !par->extradata_size) {
        const AVBitStreamFilter *f = av_bsf_get_by_name("extract_extradata");
        int ret = f ? av_bsf_alloc(f, &d->extract) : AVERROR_BSF_NOT_FOUND;
        if (ret < 0 || (ret = avcodec_parameters_copy(d->extract->par_in, par)) < 0 ||
            (ret = av_bsf_init(d->extract)) < 0)
            av_bsf_free(&d->extract);
        return ret;
    }
    if (!codec || !(d->video = avcodec_alloc_context3(codec)))
        return AVERROR_DECODER_NOT_FOUND;
    int ret = avcodec_parameters_to_context(d->video, par);
    if (ret < 0)
        goto fail;
    d->video->pkt_timebase = d->video_time_base;
    /* The GPU decodes when it can. Software uses slice threads: frame threads hold
     * frames in flight that come out too late at a clip's end. 4K without a GPU needs
     * frame threads too, or it can't keep up. */
    int gpu = use_gpu && av_hwdevice_ctx_create(&d->video->hw_device_ctx, AV_HWDEVICE_TYPE_D3D11VA, NULL, NULL, 0) == 0;
    if (gpu)
        d->video->get_format = pick_format;
    d->video->thread_type = par->width > 1920 && !gpu ? FF_THREAD_FRAME | FF_THREAD_SLICE : FF_THREAD_SLICE;
    d->video->thread_count = 0; /* one per core */
    if ((ret = avcodec_open2(d->video, codec, NULL)) >= 0)
        return ret;
fail:
    avcodec_free_context(&d->video); /* no decoder: its frames are skipped */
    char reason[AV_ERROR_MAX_STRING_SIZE];
    av_strerror(ret, reason, sizeof reason);
    av_log(NULL, AV_LOG_ERROR, "kbdec: can't open the %s decoder: %s\n", avcodec_get_name(par->codec_id), reason);
    return ret;
}

/* Packet p through d->extract: once it holds VC-1's sequence header, the decoder opens. */
static int take_header(KbDecoder *d, const AVPacket *p)
{
    AVPacket *out = av_packet_alloc();
    int ret = out ? av_packet_ref(out, p) : AVERROR(ENOMEM);
    if (ret >= 0 && (ret = av_bsf_send_packet(d->extract, out)) >= 0 && (ret = av_bsf_receive_packet(d->extract, out)) >= 0) {
        size_t size;
        const uint8_t *header = av_packet_get_side_data(out, AV_PKT_DATA_NEW_EXTRADATA, &size);
        AVCodecParameters *par = header ? avcodec_parameters_alloc() : NULL;
        if (header && (!par || (ret = avcodec_parameters_copy(par, d->extract->par_in)) < 0 ||
                       !(par->extradata = av_mallocz(size + AV_INPUT_BUFFER_PADDING_SIZE))))
            ret = ret < 0 ? ret : AVERROR(ENOMEM);
        else if (header) {
            memcpy(par->extradata, header, size);
            par->extradata_size = (int)size;
            ret = open_video(d, par);
        }
        avcodec_parameters_free(&par);
    }
    av_packet_free(&out);
    return ret == AVERROR(EAGAIN) ? 0 : ret;
}

static void free_parameters(void *opaque, uint8_t *data)
{
    AVCodecParameters *par = (AVCodecParameters *)data;
    avcodec_parameters_free(&par);
}

/* A copy of `src`, in a buffer the video packets share (opaque_ref); NULL without memory. */
static AVBufferRef *share_parameters(const AVCodecParameters *src)
{
    AVCodecParameters *par = avcodec_parameters_alloc();
    AVBufferRef *buf = par && avcodec_parameters_copy(par, src) >= 0
        ? av_buffer_create((uint8_t *)par, sizeof *par, free_parameters, NULL, 0) : NULL;
    if (!buf)
        avcodec_parameters_free(&par);
    return buf;
}

/* Opens the MPEG-TS stream `read` delivers, its audio mixed to `channels`; on failure
 * NULL, and why in err. */
KB_API KbDecoder *kb_open(kb_read_fn read, void *opaque, int channels, char *err, int err_len)
{
    const char *step = "allocating";
    int ret = AVERROR(ENOMEM);
    KbDecoder *d = av_mallocz(sizeof *d);
    if (!d)
        goto fail;
    d->read = read;
    d->opaque = opaque;
    d->channels = channels;
    d->pkt = av_packet_alloc();
    d->sub_pkt = av_packet_alloc();
    d->video_frame = av_frame_alloc();
    d->video_copy = av_frame_alloc();
    d->planar = av_frame_alloc();
    d->deinterlaced = av_frame_alloc();
    d->detected = av_frame_alloc();
    d->audio_frame = av_frame_alloc();
    d->fmt = avformat_alloc_context();
    uint8_t *buffer = av_malloc(IO_BUFFER);
    if (buffer && !(d->io = avio_alloc_context(buffer, IO_BUFFER, 0, d, io_read, NULL, NULL)))
        av_free(buffer);
    if (!d->pkt || !d->sub_pkt || !d->video_frame || !d->video_copy || !d->planar || !d->deinterlaced || !d->detected ||
        !d->audio_frame || !d->fmt || !d->io)
        goto fail;
    d->fmt->pb = d->io;
    /* A jump can cut the old clip mid-packet: its stub would garble the picture. */
    d->fmt->flags |= AVFMT_FLAG_DISCARD_CORRUPT;

    step = "opening the stream";
    if ((ret = avformat_open_input(&d->fmt, NULL, av_find_input_format("mpegts"), NULL)) < 0)
        goto fail;
    step = "probing streams";
    if ((ret = avformat_find_stream_info(d->fmt, NULL)) < 0)
        goto fail;

    step = "finding a video stream";
    if ((ret = av_find_best_stream(d->fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0)) < 0)
        goto fail;
    AVStream *st = d->fmt->streams[ret];
    d->video_time_base = st->time_base;
    ret = AVERROR(ENOMEM);
    if (!(d->video_par = share_parameters(st->codecpar)) || !(d->decoding_par = av_buffer_ref(d->video_par)))
        goto fail;

    /* A video decoder that won't open skips the picture, not the sound too. */
    open_video(d, st->codecpar);
    return d;

fail:
    if (err && err_len > 0) {
        char reason[AV_ERROR_MAX_STRING_SIZE];
        av_strerror(ret, reason, sizeof reason);
        snprintf(err, err_len, "%s: %s", step, reason);
    }
    kb_close(d);
    return NULL;
}

/* An audio stream that plays: not the AC-3 core in a TrueHD track, which FFmpeg makes a
 * stream of its own with the same PID. The TrueHD plays instead, all its channels. */
static int is_track(const KbDecoder *d, const AVStream *st)
{
    if (st->codecpar->codec_type != AVMEDIA_TYPE_AUDIO)
        return 0;
    if (st->codecpar->codec_id == AV_CODEC_ID_AC3)
        for (unsigned i = 0; i < d->fmt->nb_streams; i++)
            if (d->fmt->streams[i]->id == st->id && d->fmt->streams[i]->codecpar->codec_id == AV_CODEC_ID_TRUEHD)
                return 0;
    return 1;
}

/* The chosen audio PID's track. */
static int is_audio(const KbDecoder *d, const AVStream *st, int pid)
{
    return st->id == pid && is_track(d, st);
}

/* (Re)opens the audio decoder for st's codec, which can change from clip to clip. */
static int open_audio(KbDecoder *d, const AVStream *st)
{
    const AVCodec *codec = avcodec_find_decoder(st->codecpar->codec_id);
    avcodec_free_context(&d->audio);
    if (!codec || !(d->audio = avcodec_alloc_context3(codec)))
        return AVERROR_DECODER_NOT_FOUND;
    avcodec_parameters_to_context(d->audio, st->codecpar);
    d->audio->pkt_timebase = st->time_base;
    int ret = avcodec_open2(d->audio, codec, NULL);
    if (ret < 0)
        avcodec_free_context(&d->audio);
    return ret;
}

/* A backlog packet's time, in µs. */
static int64_t backlog_us(const KbDecoder *d, const AVPacket *p)
{
    return to_us(p->pts, d->fmt->streams[p->stream_index]->time_base);
}

/* Whether a packet at `at` is within BACKLOG_US of the newest, either side: a stray
 * time far ahead would otherwise keep the whole backlog. */
static int near_newest(int64_t at, int64_t newest)
{
    return newest == INT64_MIN || at == INT64_MIN || (at >= newest - BACKLOG_US && at <= newest + BACKLOG_US);
}

/* Keeps d->pkt (taking it) in the backlog, dropping what's not near it in time. */
static void keep_audio(KbDecoder *d, const AVStream *st)
{
    AVPacket *p = av_packet_alloc();
    if (!p) {
        av_packet_unref(d->pkt);
        return;
    }
    av_packet_move_ref(p, d->pkt);
    int64_t newest = to_us(p->pts, st->time_base);
    while (d->backlog_len > 0) {
        AVPacket *old = d->backlog[d->backlog_head];
        if (d->backlog_len < BACKLOG_MAX && near_newest(backlog_us(d, old), newest))
            break;
        av_packet_free(&old);
        d->backlog_head = (d->backlog_head + 1) % BACKLOG_MAX;
        d->backlog_len--;
        if (d->replay > d->backlog_len)
            d->replay = d->backlog_len;
    }
    d->backlog[(d->backlog_head + d->backlog_len++) % BACKLOG_MAX] = p;
}

/* Another audio track was picked: the next kb_read calls decode it from the backlog
 * first, so it's heard at once. Call from kb_read's thread. */
KB_API void kb_audio_switch(KbDecoder *d)
{
    avcodec_free_context(&d->audio); /* reopened for the new track's parameters */
    d->replay = d->backlog_len;
}

/* Decodes d->pkt into 48 kHz 16-bit in d->channels; returns the number of sample frames. */
static int decode_audio(KbDecoder *d, const AVStream *st, KbAudio *out)
{
    if ((!d->audio || d->audio->codec_id != st->codecpar->codec_id) && open_audio(d, st) < 0)
        return 0;
    if (avcodec_send_packet(d->audio, d->pkt) < 0)
        return 0; /* a corrupt packet is just skipped */
    AVFrame *f = d->audio_frame;
    out->frames = 0;
    out->pts_us = INT64_MIN;
    while (avcodec_receive_frame(d->audio, f) == 0) {
        if (!d->swr || f->format != d->swr_format || f->sample_rate != d->swr_rate ||
            av_channel_layout_compare(&f->ch_layout, &d->swr_layout)) {
            AVChannelLayout layout; /* 5.1 and 7.1 as the player's waveOut format has them */
            av_channel_layout_default(&layout, d->channels);
            swr_free(&d->swr);
            if (swr_alloc_set_opts2(&d->swr, &layout, AV_SAMPLE_FMT_S16, OUT_RATE,
                                    &f->ch_layout, f->format, f->sample_rate, 0, NULL) < 0 ||
                swr_init(d->swr) < 0) {
                swr_free(&d->swr);
                continue;
            }
            d->swr_format = f->format;
            d->swr_rate = f->sample_rate;
            av_channel_layout_uninit(&d->swr_layout);
            av_channel_layout_copy(&d->swr_layout, &f->ch_layout);
        }
        int room = swr_get_out_samples(d->swr, f->nb_samples);
        if (out->frames + room > d->pcm_frames) {
            int16_t *grown = av_realloc(d->pcm, (size_t)(out->frames + room) * d->channels * sizeof *grown);
            if (!grown)
                break;
            d->pcm = grown;
            d->pcm_frames = out->frames + room;
        }
        uint8_t *dst = (uint8_t *)(d->pcm + out->frames * d->channels);
        int n = swr_convert(d->swr, &dst, room, (const uint8_t **)f->extended_data, f->nb_samples);
        if (n > 0) {
            if (out->frames == 0)
                out->pts_us = to_us(f->best_effort_timestamp, st->time_base);
            out->codec = avcodec_get_name(d->audio->codec_id);
            out->profile = avcodec_profile_name(d->audio->codec_id, d->audio->profile);
            out->channels = f->ch_layout.nb_channels;
            out->rate = f->sample_rate;
            out->frames += n;
        }
    }
    out->samples = d->pcm;
    return out->frames;
}

/* Reads on, decoding audio_pid. Returns 1 with a video packet in *packet, 2 with
 * audio in *audio, 4 with a sub_pid PES in *sub (both valid until the next call),
 * 3 at a jump, 0 at the end, or a negative AVERROR. */
KB_API int kb_read(KbDecoder *d, void **packet, KbAudio *audio, int audio_pid, KbData *sub, int sub_pid)
{
    av_packet_unref(d->sub_pkt);
    while (d->replay > 0) {
        const AVPacket *p = d->backlog[(d->backlog_head + d->backlog_len - d->replay--) % BACKLOG_MAX];
        const AVStream *st = d->fmt->streams[p->stream_index];
        int64_t newest = backlog_us(d, d->backlog[(d->backlog_head + d->backlog_len - 1) % BACKLOG_MAX]);
        if (!is_audio(d, st, audio_pid) || !near_newest(backlog_us(d, p), newest) || av_packet_ref(d->pkt, p) < 0)
            continue;
        int decoded = decode_audio(d, st, audio) > 0;
        av_packet_unref(d->pkt);
        if (decoded)
            return 2;
    }
    for (;;) {
        int ret = av_read_frame(d->fmt, d->pkt);
        if (ret == AVERROR_EOF && d->jumped) {
            /* The old clip is done: drop half-assembled packets and carry on. */
            avformat_flush(d->fmt);
            d->jumped = 0;
            d->io->eof_reached = 0;
            return 3;
        }
        if (ret < 0)
            return ret == AVERROR_EOF ? 0 : ret;
        if (d->jumped) {
            /* The old clip's flushed leftovers: possibly cut short, nothing marks it. */
            av_packet_unref(d->pkt);
            continue;
        }
        const AVStream *st = d->fmt->streams[d->pkt->stream_index];
        if (st->id == audio_pid)
            d->audio_bytes += d->pkt->size; /* all of it: TrueHD with its AC-3 core */
        if (st->id == VIDEO_PID && st->codecpar->codec_type == AVMEDIA_TYPE_VIDEO) {
            d->video_bytes += d->pkt->size;
            AVPacket *p = av_packet_alloc();
            if (!p) {
                av_packet_unref(d->pkt);
                return AVERROR(ENOMEM);
            }
            av_packet_move_ref(p, d->pkt);
            /* Every packet carries its codec parameters: a skip may drop the first. */
            if (st->codecpar->codec_id != ((AVCodecParameters *)d->video_par->data)->codec_id) {
                AVBufferRef *par = share_parameters(st->codecpar);
                if (!par) {
                    av_packet_free(&p);
                    return AVERROR(ENOMEM);
                }
                /* The demuxer keeps the first codec's extradata and colours: drop them,
                 * or an H.264 extra takes the HEVC film's PQ. */
                AVCodecParameters *new_par = (AVCodecParameters *)par->data;
                av_freep(&new_par->extradata);
                new_par->extradata_size = 0;
                new_par->color_range = AVCOL_RANGE_UNSPECIFIED;
                new_par->color_primaries = AVCOL_PRI_UNSPECIFIED;
                new_par->color_trc = AVCOL_TRC_UNSPECIFIED;
                new_par->color_space = AVCOL_SPC_UNSPECIFIED;
                new_par->chroma_location = AVCHROMA_LOC_UNSPECIFIED;
                av_buffer_unref(&d->video_par);
                d->video_par = par;
            }
            if (!(p->opaque_ref = av_buffer_ref(d->video_par))) {
                av_packet_free(&p);
                return AVERROR(ENOMEM);
            }
            *packet = p;
            return 1;
        }
        if (sub_pid && st->id == sub_pid) {
            av_packet_move_ref(d->sub_pkt, d->pkt);
            sub->data = d->sub_pkt->data;
            sub->size = d->sub_pkt->size;
            sub->pts_us = to_us(d->sub_pkt->pts, st->time_base);
            return 4;
        }
        int decoded = is_audio(d, st, audio_pid) && decode_audio(d, st, audio) > 0;
        if (is_track(d, st))
            keep_audio(d, st); /* any track: the user may pick it (kb_audio_switch) */
        else
            av_packet_unref(d->pkt);
        if (decoded)
            return 2;
    }
}

/* Bytes read so far (see KbDecoder); call from kb_read's thread. */
KB_API void kb_bytes(KbDecoder *d, int64_t *video, int64_t *audio)
{
    *video = d->video_bytes;
    *audio = d->audio_bytes;
}

KB_API void kb_packet_free(void *packet)
{
    AVPacket *p = packet;
    av_packet_free(&p);
}

/* Gives the video decoder a packet (taking it), or NULL to drain; then kb_video_receive. */
KB_API int kb_video_send(KbDecoder *d, void *packet)
{
    AVPacket *p = packet;
    if (p && p->opaque_ref->data != d->decoding_par->data) {
        AVBufferRef *par = av_buffer_ref(p->opaque_ref);
        if (!par) {
            av_packet_free(&p);
            return AVERROR(ENOMEM);
        }
        av_buffer_unref(&d->decoding_par);
        d->decoding_par = par;
        int ret = open_video(d, (const AVCodecParameters *)par->data);
        if (ret < 0) {
            av_packet_free(&p);
            return ret;
        }
    }
    if (p && d->extract) { /* until a packet with the header, which then goes to the new decoder */
        int ret = take_header(d, p);
        if (ret < 0 || !d->video) {
            av_packet_free(&p);
            return ret;
        }
    }
    if (!d->video) {
        av_packet_free(&p);
        return AVERROR_DECODER_NOT_FOUND;
    }
    int ret = avcodec_send_packet(d->video, p);
    av_packet_free(&p);
    return ret == AVERROR_INVALIDDATA ? 0 : ret; /* a corrupt packet is just skipped */
}

/* At a jump, after draining: resets the decoder for the new clip. */
KB_API void kb_video_flush(KbDecoder *d)
{
    if (d->video)
        avcodec_flush_buffers(d->video);
    avfilter_graph_free(&d->graph); /* with the frames it holds */
    avfilter_graph_free(&d->detect);
    d->waiting = NULL;
    d->repeats = 0;
    d->film = 0;
}

static int field_order(const AVFrame *f)
{
    return !(f->flags & AV_FRAME_FLAG_INTERLACED) ? 0 : f->flags & AV_FRAME_FLAG_TOP_FIELD_FIRST ? 1 : 2;
}

/* A graph of buffer, then chain's filters (name and options pairs, NULL-ended), then
 * buffersink, for frames like f. */
static int open_chain(KbDecoder *d, AVFilterGraph **graph, AVFilterContext **src, AVFilterContext **sink, const AVFrame *f,
                      const char *const *chain)
{
    char args[256];
    avfilter_graph_free(graph);
    if (!(*graph = avfilter_graph_alloc()))
        return AVERROR(ENOMEM);
    snprintf(args, sizeof args, "video_size=%dx%d:pix_fmt=%d:time_base=%d/%d:sar=%d/%d:colorspace=%d:range=%d",
             f->width, f->height, f->format, d->video->pkt_timebase.num, d->video->pkt_timebase.den,
             f->sample_aspect_ratio.num, FFMAX(f->sample_aspect_ratio.den, 1), f->colorspace, f->color_range);
    int ret = avfilter_graph_create_filter(src, avfilter_get_by_name("buffer"), "in", args, NULL, *graph);
    AVFilterContext *last = *src;
    for (int i = 0; ret >= 0 && chain[i]; i += 2) {
        AVFilterContext *next;
        if ((ret = avfilter_graph_create_filter(&next, avfilter_get_by_name(chain[i]), chain[i], chain[i + 1], NULL, *graph)) >= 0)
            ret = avfilter_link(last, 0, next, 0);
        last = next;
    }
    if (ret < 0 || (ret = avfilter_graph_create_filter(sink, avfilter_get_by_name("buffersink"), "out", NULL, NULL, *graph)) < 0 ||
        (ret = avfilter_link(last, 0, *sink, 0)) < 0 || (ret = avfilter_graph_config(*graph, NULL)) < 0)
        avfilter_graph_free(graph);
    return ret;
}

/* Sets up the deinterlacer for frames like f: telecined film goes back to its film frames
 * (fields matched, the repeated frame of each five dropped, what's still combed
 * deinterlaced); video makes a picture of each field. */
static int open_deinterlacer(KbDecoder *d, const AVFrame *f, int film)
{
    static const char *const film_chain[] = {"fieldmatch", "order=auto:combmatch=full",
                                             "bwdif",      "mode=send_frame:parity=auto:deint=interlaced",
                                             "decimate",   "",
                                             NULL};
    static const char *const video_chain[] = {"bwdif", "mode=send_field:parity=auto:deint=interlaced", NULL};
    int ret = open_chain(d, &d->graph, &d->src, &d->sink, f, film ? film_chain : video_chain);
    if (ret < 0)
        return ret;
    d->graph_w = f->width;
    d->graph_h = f->height;
    d->graph_format = f->format;
    d->graph_film = film;
    av_log(NULL, AV_LOG_INFO, "kbdec: %s\n", film ? "telecined film: back to its film frames" : "interlaced video: a picture per field");
    return 0;
}

/* Whether the video is telecined film, as the frames up to f show: in 3:2 pulldown two
 * frames of each five repeat a field; in video none do. Undecided, it stays as it was. */
static int telecined(KbDecoder *d, AVFrame *f)
{
    static const char *const idet[] = {"idet", "", NULL};
    int ret;
    if ((!d->detect || d->detect_w != f->width || d->detect_h != f->height || d->detect_format != f->format)) {
        if (open_chain(d, &d->detect, &d->detect_src, &d->detect_sink, f, idet) < 0)
            return d->film; /* no idet: as it was */
        d->detect_w = f->width;
        d->detect_h = f->height;
        d->detect_format = f->format;
    }
    if (av_buffersrc_add_frame_flags(d->detect_src, f, AV_BUFFERSRC_FLAG_KEEP_REF) < 0)
        return d->film;
    while ((ret = av_buffersink_get_frame(d->detect_sink, d->detected)) >= 0) {
        const AVDictionaryEntry *e = av_dict_get(d->detected->metadata, "lavfi.idet.repeated.current_frame", NULL, 0);
        d->repeats = d->repeats << 1 | (e && strcmp(e->value, "neither") != 0);
        av_frame_unref(d->detected);
    }
    int repeated = 0; /* in the last 30 frames: 12 for clean 3:2 pulldown */
    for (uint32_t r = d->repeats & 0x3FFFFFFF; r; r &= r - 1)
        repeated++;
    if (repeated >= 8)
        d->film = 1;
    else if (repeated <= 2)
        d->film = 0;
    return d->film;
}

/* NV12 or P010 frame f as yuv420p or yuv420p10 in a buffer of its own: the filters take
 * planar formats and keep the frames around. */
static int split_chroma(KbDecoder *d, const AVFrame *f, const AVFrame *hw)
{
    AVFrame *p = d->planar;
    int ten_bit = f->format == AV_PIX_FMT_P010LE;
    av_frame_unref(p);
    p->format = ten_bit ? AV_PIX_FMT_YUV420P10LE : AV_PIX_FMT_YUV420P;
    p->width = f->width;
    p->height = f->height;
    int ret = av_frame_get_buffer(p, 0);
    if (ret < 0 || (ret = av_frame_copy_props(p, hw)) < 0)
        return ret;
    int cw = (f->width + 1) / 2;
    if (ten_bit) { /* P010's 10 bits sit high in each 16, yuv420p10's low */
        for (int y = 0; y < f->height; y++) {
            const uint16_t *src = (const uint16_t *)(f->data[0] + y * f->linesize[0]);
            uint16_t *dst = (uint16_t *)(p->data[0] + y * p->linesize[0]);
            for (int x = 0; x < f->width; x++)
                dst[x] = src[x] >> 6;
        }
        for (int y = 0; y < (f->height + 1) / 2; y++) {
            const uint16_t *uv = (const uint16_t *)(f->data[1] + y * f->linesize[1]);
            uint16_t *u = (uint16_t *)(p->data[1] + y * p->linesize[1]), *v = (uint16_t *)(p->data[2] + y * p->linesize[2]);
            for (int x = 0; x < cw; x++) {
                u[x] = uv[2 * x] >> 6;
                v[x] = uv[2 * x + 1] >> 6;
            }
        }
        return 0;
    }
    for (int y = 0; y < f->height; y++)
        memcpy(p->data[0] + y * p->linesize[0], f->data[0] + y * f->linesize[0], f->width);
    for (int y = 0; y < (f->height + 1) / 2; y++) {
        const uint8_t *uv = f->data[1] + y * f->linesize[1];
        uint8_t *u = p->data[1] + y * p->linesize[1], *v = p->data[2] + y * p->linesize[2];
        for (int x = 0; x < cw; x++) {
            u[x] = uv[2 * x];
            v[x] = uv[2 * x + 1];
        }
    }
    return 0;
}

/* Describes frame f in *out, its pictures from pix (f, or its copy from the GPU). */
static int describe(KbDecoder *d, KbVideoFrame *out, const AVFrame *f, const AVFrame *pix, int64_t pts_us, int interlaced,
                    int gpu)
{
    out->width = f->width;
    out->height = f->height;
    out->layout = layout_of(pix->format);
    out->colorspace = f->colorspace;
    out->transfer = f->color_trc;
    out->primaries = f->color_primaries;
    for (int i = 0; i < 3; i++) {
        out->planes[i] = pix->data[i];
        out->strides[i] = pix->linesize[i];
    }
    out->pts_us = pts_us;
    out->chroma_location = f->chroma_location;
    out->codec = avcodec_get_name(d->video->codec_id);
    out->profile = avcodec_profile_name(d->video->codec_id, d->video->profile);
    out->sar_num = f->sample_aspect_ratio.num;
    out->sar_den = f->sample_aspect_ratio.den;
    out->interlaced = interlaced;
    out->gpu = gpu;
    /* ST 2094-40's maxscl, the scene's brightest R, G and B, as fractions of 10000 nits */
    const AVFrameSideData *plus = av_frame_get_side_data(f, AV_FRAME_DATA_DYNAMIC_HDR_PLUS);
    out->scene_nits = 0;
    if (plus && ((const AVDynamicHDRPlus *)plus->data)->num_windows > 0)
        for (int i = 0; i < 3; i++) {
            int nits = (int)(av_q2d(((const AVDynamicHDRPlus *)plus->data)->params[0].maxscl[i]) * 10000);
            out->scene_nits = FFMAX(out->scene_nits, nits);
        }
    const AVFrameSideData *cll = av_frame_get_side_data(f, AV_FRAME_DATA_CONTENT_LIGHT_LEVEL);
    const AVFrameSideData *mastering = av_frame_get_side_data(f, AV_FRAME_DATA_MASTERING_DISPLAY_METADATA);
    out->content_nits = cll ? (int)((const AVContentLightMetadata *)cll->data)->MaxCLL : 0;
    if (!out->content_nits && mastering && ((const AVMasteringDisplayMetadata *)mastering->data)->has_luminance)
        out->content_nits = (int)av_q2d(((const AVMasteringDisplayMetadata *)mastering->data)->max_luminance);
    return 1;
}

/* 1 with the next frame in *out, 0 for another packet, or a negative AVERROR. */
KB_API int kb_video_receive(KbDecoder *d, KbVideoFrame *out)
{
    const AVFrame *hw = d->video_frame; /* the decoded frame, with its properties */
    if (!d->video)
        return 0;
    for (;;) {
        int ret;
        if (d->graph) {
            AVFrame *o = d->deinterlaced;
            av_frame_unref(o);
            ret = av_buffersink_get_frame(d->sink, o);
            if (ret >= 0) { /* how it was coded and decoded rides along in opaque, set below */
                int coded = (int)(intptr_t)o->opaque;
                return describe(d, out, o, o, to_us(o->pts, av_buffersink_get_time_base(d->sink)), coded & 3, coded >> 2);
            }
            if (ret == AVERROR_EOF && d->waiting) { /* drained: the waiting frame starts the new graph */
                AVFrame *in = d->waiting;
                d->waiting = NULL;
                if ((ret = open_deinterlacer(d, in, d->film)) < 0 ||
                    (ret = av_buffersrc_add_frame_flags(d->src, in, AV_BUFFERSRC_FLAG_KEEP_REF)) < 0)
                    return ret;
                continue;
            }
            if (ret != AVERROR(EAGAIN))
                return ret; /* AVERROR_EOF once drained */
        }
        ret = avcodec_receive_frame(d->video, d->video_frame);
        if (ret == AVERROR(EAGAIN))
            return 0;
        if (ret == AVERROR_EOF && d->graph) {
            if ((ret = av_buffersrc_add_frame(d->src, NULL)) < 0) /* drain bwdif's last frame too */
                return ret;
            continue;
        }
        if (ret < 0)
            return ret;
        const AVFrame *f = hw;
        if (hw->format == AV_PIX_FMT_D3D11) {
            /* Copied back from the GPU into the last frame's buffer: fresh 4K buffers page-fault. */
            AVFrame *c = d->video_copy;
            enum AVPixelFormat sw = ((AVHWFramesContext *)hw->hw_frames_ctx->data)->sw_format;
            if (c->format != sw || c->width != hw->width || c->height != hw->height)
                av_frame_unref(c);
            if ((ret = av_hwframe_transfer_data(c, hw, 0)) < 0)
                return ret;
            f = c;
        }
        int interlaced = field_order(hw), gpu = hw->format == AV_PIX_FMT_D3D11;
        /* The filters take planar formats: NV12 and P010 are split. */
        int planar = f->format == AV_PIX_FMT_YUV420P || f->format == AV_PIX_FMT_YUV420P10LE;
        int splittable = f->format == AV_PIX_FMT_NV12 || f->format == AV_PIX_FMT_P010LE;
        if ((!interlaced && !d->graph) || !use_deinterlacer || (!planar && !splittable))
            return describe(d, out, hw, f, to_us(hw->best_effort_timestamp, d->video->pkt_timebase), interlaced, gpu);
        if (!planar) {
            if ((ret = split_chroma(d, f, hw)) < 0)
                return ret;
            f = d->planar;
        }
        AVFrame *in = (AVFrame *)f; /* d->video_frame or d->planar: ours */
        in->pts = hw->best_effort_timestamp;
        in->opaque = (void *)(intptr_t)(interlaced | gpu << 2);
        int film = telecined(d, in);
        /* A new size, format (a new clip) or kind gets a new graph, once the old one has drained. */
        if (d->graph && (d->graph_w != f->width || d->graph_h != f->height || d->graph_format != f->format || d->graph_film != film)) {
            d->waiting = in;
            if ((ret = av_buffersrc_add_frame(d->src, NULL)) < 0)
                return ret;
            continue;
        }
        if ((!d->graph && (ret = open_deinterlacer(d, in, film)) < 0) ||
            (ret = av_buffersrc_add_frame_flags(d->src, in, AV_BUFFERSRC_FLAG_KEEP_REF)) < 0)
            return ret;
    }
}
