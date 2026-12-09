#include <VideoToolbox/VideoToolbox.h>
#include <libavcodec/avcodec.h>
#include <libavutil/error.h>
#include <libavutil/hwcontext.h>
#include <stdlib.h>
#include <string.h>

struct ScrapAv1Decoder {
    AVCodecContext *codec;
    AVPacket *packet;
    AVFrame *hardware_frame;
    AVFrame *output_frame;
};

struct ScrapAv1Frame {
    const uint8_t *y;
    const uint8_t *uv;
    int y_stride;
    int uv_stride;
    int width;
    int height;
    int full_range;
    int colorspace;
};

static enum AVPixelFormat select_videotoolbox(
    AVCodecContext *context, const enum AVPixelFormat *formats) {
    (void) context;
    for (; *formats != AV_PIX_FMT_NONE; ++formats) {
        if (*formats == AV_PIX_FMT_VIDEOTOOLBOX) {
            return *formats;
        }
    }
    return AV_PIX_FMT_NONE;
}

void scrap_av1_videotoolbox_free(struct ScrapAv1Decoder *decoder) {
    if (decoder) {
        av_frame_free(&decoder->hardware_frame);
        av_frame_free(&decoder->output_frame);
        av_packet_free(&decoder->packet);
        avcodec_free_context(&decoder->codec);
        free(decoder);
    }
}

struct ScrapAv1Decoder *scrap_av1_videotoolbox_open(void) {
    const CMVideoCodecType av1 = 0x61763031; /* av01 */
    if (!VTIsHardwareDecodeSupported(av1)) {
        return NULL;
    }
    const AVCodec *codec = avcodec_find_decoder_by_name("av1");
    if (!codec) {
        return NULL;
    }
    for (int i = 0;; ++i) {
        const AVCodecHWConfig *config = avcodec_get_hw_config(codec, i);
        if (!config) {
            return NULL;
        }
        if (config->device_type == AV_HWDEVICE_TYPE_VIDEOTOOLBOX &&
            config->pix_fmt == AV_PIX_FMT_VIDEOTOOLBOX &&
            (config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX)) {
            break;
        }
    }

    struct ScrapAv1Decoder *decoder = calloc(1, sizeof(*decoder));
    if (!decoder) {
        return NULL;
    }
    decoder->codec = avcodec_alloc_context3(codec);
    decoder->packet = av_packet_alloc();
    decoder->hardware_frame = av_frame_alloc();
    decoder->output_frame = av_frame_alloc();
    if (!decoder->codec || !decoder->packet || !decoder->hardware_frame ||
        !decoder->output_frame) {
        scrap_av1_videotoolbox_free(decoder);
        return NULL;
    }
    decoder->codec->get_format = select_videotoolbox;
    decoder->codec->thread_count = 1;
    decoder->codec->flags |= AV_CODEC_FLAG_LOW_DELAY;
    decoder->codec->max_pixels = 128 * 1024 * 1024;
    if (av_hwdevice_ctx_create(&decoder->codec->hw_device_ctx,
                               AV_HWDEVICE_TYPE_VIDEOTOOLBOX, NULL, NULL, 0) < 0 ||
        avcodec_open2(decoder->codec, codec, NULL) < 0) {
        scrap_av1_videotoolbox_free(decoder);
        return NULL;
    }
    return decoder;
}

int scrap_av1_videotoolbox_decode(struct ScrapAv1Decoder *decoder,
                                  const uint8_t *data, int length,
                                  struct ScrapAv1Frame *frame) {
    if (length <= 0) {
        return AVERROR(EINVAL);
    }
    av_frame_unref(decoder->output_frame);
    int result = av_new_packet(decoder->packet, length);
    if (result < 0) {
        return result;
    }
    /* An owned packet provides the zero padding required by libavcodec. */
    memcpy(decoder->packet->data, data, length);
    result = avcodec_send_packet(decoder->codec, decoder->packet);
    av_packet_unref(decoder->packet);
    if (result < 0) {
        return result;
    }

    int produced = 0;
    while ((result = avcodec_receive_frame(decoder->codec, decoder->hardware_frame)) == 0) {
        const AVFrame *hardware = decoder->hardware_frame;
        const CVPixelBufferRef buffer = hardware->format == AV_PIX_FMT_VIDEOTOOLBOX
            ? (CVPixelBufferRef)hardware->data[3] : NULL;
        const int full_range = buffer && CVPixelBufferGetPixelFormatType(buffer)
            == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
        const enum AVColorSpace colorspace = hardware->colorspace != AVCOL_SPC_UNSPECIFIED
            ? hardware->colorspace : decoder->codec->colorspace;
        av_frame_unref(decoder->output_frame);
        /* The RGB converter can read the VideoToolbox planes directly. */
        result = av_hwframe_map(decoder->output_frame, decoder->hardware_frame,
                                AV_HWFRAME_MAP_READ);
        if (result < 0) {
            av_frame_unref(decoder->output_frame);
            result = av_hwframe_transfer_data(decoder->output_frame, decoder->hardware_frame, 0);
        }
        av_frame_unref(decoder->hardware_frame);
        if (result < 0) {
            return result;
        }
        const AVFrame *output = decoder->output_frame;
        if (output->format != AV_PIX_FMT_NV12 || !output->data[0] || !output->data[1] ||
            output->width <= 0 || output->height <= 0 ||
            output->linesize[0] < output->width ||
            output->linesize[1] < 2 * ((output->width + 1) / 2)) {
            return AVERROR(ENOSYS);
        }
        *frame = (struct ScrapAv1Frame) {
            .y = output->data[0],
            .uv = output->data[1],
            .y_stride = output->linesize[0],
            .uv_stride = output->linesize[1],
            .width = output->width,
            .height = output->height,
            .full_range = full_range,
            .colorspace = colorspace,
        };
        produced = 1;
    }
    return result == AVERROR(EAGAIN) ? produced : result;
}
