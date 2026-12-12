//! Pure helpers: parsing PipeWire format pods into [`CameraFormat`]s, building the pods a stream
//! connects with, repacking camera buffers into tight planes, and reading default-device
//! metadata. Nothing here talks to PipeWire.

use std::collections::HashSet;
use std::io::Cursor;

use anyhow::{Context, anyhow};
use pipewire::spa::param::ParamType;
use pipewire::spa::param::audio::AudioFormat;
use pipewire::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pipewire::spa::param::video::VideoFormat;
use pipewire::spa::pod::deserialize::PodDeserializer;
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{CanonicalFixedSizedPod, ChoiceValue, Object, Property, Value};
use pipewire::spa::utils::{Choice, ChoiceEnum, Fraction, Id, Rectangle, SpaTypes};

use super::{CameraFormat, PixelFormat};

/// Sizes offered when a camera reports a continuous or stepped range.
const COMMON_SIZES: [(u32, u32); 12] = [
    (3840, 2160),
    (2560, 1440),
    (1920, 1080),
    (1600, 1200),
    (1280, 720),
    (1024, 768),
    (800, 600),
    (640, 480),
    (640, 360),
    (352, 288),
    (320, 240),
    (160, 120),
];

/// Frame rates offered when a camera reports a range.
const COMMON_RATES: [u32; 8] = [60, 30, 25, 24, 20, 15, 10, 5];

/// The values a pod property allows.
enum Allowed<T> {
    List(Vec<T>),
    Range { default: T, min: T, max: T },
    Step { default: T, min: T, max: T, step: T },
}

fn allowed_choice<T: CanonicalFixedSizedPod + Clone>(choice: &Choice<T>) -> Option<Allowed<T>> {
    Some(match &choice.1 {
        ChoiceEnum::None(value) => Allowed::List(vec![value.clone()]),
        // SPA lists the default first, then the alternatives (usually repeating the default).
        ChoiceEnum::Enum {
            default,
            alternatives,
        } => Allowed::List(
            std::iter::once(default.clone())
                .chain(alternatives.iter().cloned())
                .collect(),
        ),
        ChoiceEnum::Range { default, min, max } => Allowed::Range {
            default: default.clone(),
            min: min.clone(),
            max: max.clone(),
        },
        ChoiceEnum::Step {
            default,
            min,
            max,
            step,
        } => Allowed::Step {
            default: default.clone(),
            min: min.clone(),
            max: max.clone(),
            step: step.clone(),
        },
        ChoiceEnum::Flags { .. } => return None,
    })
}

fn allowed_ids(value: &Value) -> Option<Allowed<Id>> {
    match value {
        Value::Id(id) => Some(Allowed::List(vec![*id])),
        Value::Choice(ChoiceValue::Id(choice)) => allowed_choice(choice),
        _ => None,
    }
}

fn allowed_sizes(value: &Value) -> Option<Allowed<Rectangle>> {
    match value {
        Value::Rectangle(size) => Some(Allowed::List(vec![*size])),
        Value::Choice(ChoiceValue::Rectangle(choice)) => allowed_choice(choice),
        _ => None,
    }
}

fn allowed_rates(value: &Value) -> Option<Allowed<Fraction>> {
    match value {
        Value::Fraction(rate) => Some(Allowed::List(vec![*rate])),
        Value::Choice(ChoiceValue::Fraction(choice)) => allowed_choice(choice),
        _ => None,
    }
}

fn expand_sizes(allowed: Allowed<Rectangle>) -> Vec<(u32, u32)> {
    let dims = |size: Rectangle| (size.width, size.height);
    let mut sizes: Vec<(u32, u32)> = match allowed {
        Allowed::List(list) => list.into_iter().map(dims).collect(),
        Allowed::Range { default, min, max } => {
            let (min, max) = (dims(min), dims(max));
            let mut sizes: Vec<_> = COMMON_SIZES
                .into_iter()
                .filter(|&(w, h)| w >= min.0 && w <= max.0 && h >= min.1 && h <= max.1)
                .collect();
            sizes.push(dims(default));
            sizes.push(max);
            sizes
        }
        Allowed::Step {
            default,
            min,
            max,
            step,
        } => {
            let (min, max, step) = (dims(min), dims(max), dims(step));
            let on_step =
                |value: u32, min: u32, step: u32| step == 0 || (value - min).is_multiple_of(step);
            let mut sizes: Vec<_> = COMMON_SIZES
                .into_iter()
                .filter(|&(w, h)| {
                    w >= min.0
                        && w <= max.0
                        && h >= min.1
                        && h <= max.1
                        && on_step(w, min.0, step.0)
                        && on_step(h, min.1, step.1)
                })
                .collect();
            sizes.push(dims(default));
            sizes.push(max);
            sizes
        }
    };
    sizes.retain(|&(w, h)| w > 0 && h > 0);
    sizes
}

/// `a <= b` for fractions with a non-zero denominator.
fn fraction_le(a: Fraction, b: Fraction) -> bool {
    u64::from(a.num) * u64::from(b.denom) <= u64::from(b.num) * u64::from(a.denom)
}

fn expand_rates(allowed: Allowed<Fraction>) -> Vec<(u32, u32)> {
    let pair = |rate: Fraction| (rate.num, rate.denom);
    let mut rates: Vec<(u32, u32)> = match allowed {
        Allowed::List(list) => list.into_iter().map(pair).collect(),
        Allowed::Range { default, min, max }
        | Allowed::Step {
            default, min, max, ..
        } => {
            let mut rates: Vec<_> = COMMON_RATES
                .into_iter()
                .map(|fps| Fraction { num: fps, denom: 1 })
                .filter(|&rate| {
                    max.denom != 0
                        && (min.denom == 0 || fraction_le(min, rate))
                        && fraction_le(rate, max)
                })
                .map(pair)
                .collect();
            rates.push(pair(default));
            rates.push(pair(max));
            rates
        }
    };
    rates.retain(|&(num, den)| num > 0 && den > 0);
    rates
}

fn pixel_from_raw_id(id: Id) -> Option<PixelFormat> {
    match VideoFormat::from_raw(id.0) {
        VideoFormat::YUY2 => Some(PixelFormat::Yuy2),
        VideoFormat::NV12 => Some(PixelFormat::Nv12),
        VideoFormat::I420 => Some(PixelFormat::I420),
        _ => None,
    }
}

fn property(object: &Object, key: FormatProperties) -> Option<&Value> {
    property_raw(object, key.as_raw())
}

/// The value of property `key` of `object`.
pub(super) fn property_raw(object: &Object, key: u32) -> Option<&Value> {
    object
        .properties
        .iter()
        .find(|property| property.key == key)
        .map(|property| &property.value)
}

/// Every camera format a decoded `EnumFormat` pod describes. Formats other than MJPEG, YUY2, NV12
/// and I420 give nothing.
pub(super) fn formats_from_value(value: &Value) -> Vec<CameraFormat> {
    let Value::Object(object) = value else {
        return Vec::new();
    };
    let is_video = matches!(
        property(object, FormatProperties::MediaType),
        Some(Value::Id(id)) if id.0 == MediaType::Video.as_raw()
    );
    if !is_video {
        return Vec::new();
    }
    let Some(Value::Id(subtype)) = property(object, FormatProperties::MediaSubtype) else {
        return Vec::new();
    };
    let pixels: Vec<PixelFormat> = if subtype.0 == MediaSubtype::Mjpg.as_raw() {
        vec![PixelFormat::Mjpeg]
    } else if subtype.0 == MediaSubtype::Raw.as_raw() {
        let Some(Allowed::List(ids)) =
            property(object, FormatProperties::VideoFormat).and_then(allowed_ids)
        else {
            return Vec::new();
        };
        ids.into_iter().filter_map(pixel_from_raw_id).collect()
    } else {
        return Vec::new();
    };

    let sizes = property(object, FormatProperties::VideoSize)
        .and_then(allowed_sizes)
        .map(expand_sizes)
        .unwrap_or_default();
    let rates = property(object, FormatProperties::VideoFramerate)
        .and_then(allowed_rates)
        .map(expand_rates)
        .unwrap_or_default();

    let mut formats = Vec::new();
    for &pixel in &pixels {
        for &(width, height) in &sizes {
            for &(fps_num, fps_den) in &rates {
                formats.push(CameraFormat {
                    pixel,
                    width,
                    height,
                    fps_num,
                    fps_den,
                });
            }
        }
    }
    formats
}

/// [`formats_from_value`] for a pod's bytes.
pub(super) fn formats_from_pod(bytes: &[u8]) -> Vec<CameraFormat> {
    decode_pod(bytes).map_or_else(Vec::new, |value| formats_from_value(&value))
}

/// A pod's bytes as a value; `None` (logged) if they can't be read.
pub(super) fn decode_pod(bytes: &[u8]) -> Option<Value> {
    match PodDeserializer::deserialize_any_from(bytes) {
        Ok((_, value)) => Some(value),
        Err(error) => {
            tracing::debug!(?error, "unreadable pod");
            None
        }
    }
}

/// Removes repeated formats, keeping the first occurrence of each.
pub(super) fn dedupe(formats: Vec<CameraFormat>) -> Vec<CameraFormat> {
    let mut seen = HashSet::new();
    formats
        .into_iter()
        .filter(|format| seen.insert(*format))
        .collect()
}

pub(super) fn serialize(object: Object) -> anyhow::Result<Vec<u8>> {
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|error| anyhow!("building a pod: {error:?}"))
}

fn id_property(key: FormatProperties, id: u32) -> Property {
    Property::new(key.as_raw(), Value::Id(Id(id)))
}

/// The fixed format a camera stream connects with.
pub(super) fn camera_format_pod(format: CameraFormat) -> anyhow::Result<Vec<u8>> {
    let mut properties = vec![id_property(
        FormatProperties::MediaType,
        MediaType::Video.as_raw(),
    )];
    match format.pixel {
        PixelFormat::Mjpeg => properties.push(id_property(
            FormatProperties::MediaSubtype,
            MediaSubtype::Mjpg.as_raw(),
        )),
        raw => {
            let video_format = match raw {
                PixelFormat::Yuy2 => VideoFormat::YUY2,
                PixelFormat::Nv12 => VideoFormat::NV12,
                _ => VideoFormat::I420,
            };
            properties.push(id_property(
                FormatProperties::MediaSubtype,
                MediaSubtype::Raw.as_raw(),
            ));
            properties.push(id_property(
                FormatProperties::VideoFormat,
                video_format.as_raw(),
            ));
        }
    }
    properties.push(Property::new(
        FormatProperties::VideoSize.as_raw(),
        Value::Rectangle(Rectangle {
            width: format.width,
            height: format.height,
        }),
    ));
    properties.push(Property::new(
        FormatProperties::VideoFramerate.as_raw(),
        Value::Fraction(Fraction {
            num: format.fps_num,
            denom: format.fps_den,
        }),
    ));
    serialize(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties,
    })
}

/// A buffer request that accepts memory the camera allocates itself: plain memory, memfd and
/// dmabuf. Without it PipeWire offers only plain memory and the V4L2 node refuses the buffers.
pub(super) fn camera_buffers_pod() -> anyhow::Result<Vec<u8>> {
    use pipewire::spa::sys;
    let types =
        (1u32 << sys::SPA_DATA_MemPtr) | (1 << sys::SPA_DATA_MemFd) | (1 << sys::SPA_DATA_DmaBuf);
    let types = i32::try_from(types).context("buffer type mask")?;
    let data_type = Value::Choice(ChoiceValue::Int(Choice(
        pipewire::spa::utils::ChoiceFlags::empty(),
        ChoiceEnum::Flags {
            default: types,
            flags: vec![types],
        },
    )));
    serialize(Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![Property::new(sys::SPA_PARAM_BUFFERS_dataType, data_type)],
    })
}

/// The raw S16LE format a microphone stream connects with.
pub(super) fn microphone_format_pod(rate: u32, channels: u16) -> anyhow::Result<Vec<u8>> {
    let rate = i32::try_from(rate).context("sample rate out of range")?;
    let properties = vec![
        id_property(FormatProperties::MediaType, MediaType::Audio.as_raw()),
        id_property(FormatProperties::MediaSubtype, MediaSubtype::Raw.as_raw()),
        id_property(FormatProperties::AudioFormat, AudioFormat::S16LE.as_raw()),
        Property::new(FormatProperties::AudioRate.as_raw(), Value::Int(rate)),
        Property::new(
            FormatProperties::AudioChannels.as_raw(),
            Value::Int(i32::from(channels)),
        ),
    ];
    serialize(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties,
    })
}

/// One data block of a PipeWire buffer: the bytes the chunk covers and its row stride (0 when the
/// producer left it unset).
pub(super) struct Plane<'buf> {
    pub bytes: &'buf [u8],
    pub stride: usize,
}

/// The size of one raw frame in the tight layout [`repack`] produces.
pub(super) fn tight_len(pixel: PixelFormat, width: u32, height: u32) -> usize {
    let (w, h) = (width as usize, height as usize);
    let chroma = w.div_ceil(2) * h.div_ceil(2) * 2;
    match pixel {
        PixelFormat::Mjpeg => 0,
        PixelFormat::Yuy2 => w * 2 * h,
        PixelFormat::Nv12 | PixelFormat::I420 => w * h + chroma,
    }
}

/// Copies `rows` rows of `row_len` bytes from `src` (rows `stride` apart) onto the end of `out`.
/// Returns false, leaving `out` as it was, when `src` is too short.
fn copy_rows(out: &mut Vec<u8>, src: &[u8], stride: usize, row_len: usize, rows: usize) -> bool {
    if rows == 0 {
        return true;
    }
    if stride < row_len || src.len() < stride * (rows - 1) + row_len {
        return false;
    }
    if stride == row_len {
        out.extend_from_slice(&src[..row_len * rows]);
    } else {
        for row in 0..rows {
            let start = row * stride;
            out.extend_from_slice(&src[start..start + row_len]);
        }
    }
    true
}

/// Repacks a raw camera buffer into tight planes in `out` (replacing its contents). With one data
/// block the planes follow each other, laid out with the first block's stride; with one block per
/// plane each block's own stride applies. Returns false when the buffer is too small.
pub(super) fn repack(
    pixel: PixelFormat,
    width: u32,
    height: u32,
    planes: &[Plane<'_>],
    out: &mut Vec<u8>,
) -> bool {
    out.clear();
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let Some(first) = planes.first() else {
        return false;
    };
    let ok = match pixel {
        PixelFormat::Mjpeg => {
            out.extend_from_slice(first.bytes);
            true
        }
        PixelFormat::Yuy2 => {
            let stride = if first.stride == 0 {
                w * 2
            } else {
                first.stride
            };
            copy_rows(out, first.bytes, stride, w * 2, h)
        }
        PixelFormat::Nv12 => {
            let stride = if first.stride == 0 { w } else { first.stride };
            copy_rows(out, first.bytes, stride, w, h) && {
                let (uv, uv_stride) = match planes.get(1) {
                    Some(plane) => (plane.bytes, plane.stride.max(w)),
                    None => (first.bytes.get(stride * h..).unwrap_or(&[]), stride),
                };
                copy_rows(out, uv, uv_stride, cw * 2, ch)
            }
        }
        PixelFormat::I420 => {
            let stride = if first.stride == 0 { w } else { first.stride };
            copy_rows(out, first.bytes, stride, w, h) && {
                let chroma_stride = stride.div_ceil(2);
                let (u, u_stride, v, v_stride) = match (planes.get(1), planes.get(2)) {
                    (Some(u), Some(v)) => (u.bytes, u.stride.max(cw), v.bytes, v.stride.max(cw)),
                    _ => {
                        let rest = first.bytes.get(stride * h..).unwrap_or(&[]);
                        let v = rest.get(chroma_stride * ch..).unwrap_or(&[]);
                        (rest, chroma_stride, v, chroma_stride)
                    }
                };
                copy_rows(out, u, u_stride, cw, ch) && copy_rows(out, v, v_stride, cw, ch)
            }
        }
    };
    if !ok {
        out.clear();
    }
    ok
}

/// The `name` in a metadata value such as `{"name":"alsa_input.usb-..."}`.
pub(super) fn default_device_name(json: &str) -> Option<String> {
    let after_key = &json[json.find("\"name\"")? + "\"name\"".len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?.trim_start();
    let mut chars = after_colon.strip_prefix('"')?.chars();
    let mut name = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(name),
            '\\' => match chars.next()? {
                'n' => name.push('\n'),
                't' => name.push('\t'),
                other => name.push(other),
            },
            other => name.push(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipewire::spa::pod::ValueArray;

    fn video_object(subtype: u32, extra: Vec<Property>) -> Value {
        let mut properties = vec![
            id_property(FormatProperties::MediaType, MediaType::Video.as_raw()),
            id_property(FormatProperties::MediaSubtype, subtype),
        ];
        properties.extend(extra);
        Value::Object(Object {
            type_: SpaTypes::ObjectParamFormat.as_raw(),
            id: ParamType::EnumFormat.as_raw(),
            properties,
        })
    }

    fn size(width: u32, height: u32) -> Rectangle {
        Rectangle { width, height }
    }

    fn rate(num: u32, denom: u32) -> Fraction {
        Fraction { num, denom }
    }

    fn fps_choice(default: Fraction, alternatives: Vec<Fraction>) -> Value {
        Value::Choice(ChoiceValue::Fraction(Choice(
            pipewire::spa::utils::ChoiceFlags::empty(),
            ChoiceEnum::Enum {
                default,
                alternatives,
            },
        )))
    }

    fn mjpeg(width: u32, height: u32, num: u32) -> CameraFormat {
        CameraFormat {
            pixel: PixelFormat::Mjpeg,
            width,
            height,
            fps_num: num,
            fps_den: 1,
        }
    }

    #[test]
    fn mjpeg_with_enumerated_rates() {
        let value = video_object(
            MediaSubtype::Mjpg.as_raw(),
            vec![
                Property::new(
                    FormatProperties::VideoSize.as_raw(),
                    Value::Rectangle(size(1920, 1080)),
                ),
                Property::new(
                    FormatProperties::VideoFramerate.as_raw(),
                    fps_choice(rate(30, 1), vec![rate(30, 1), rate(15, 1)]),
                ),
            ],
        );
        assert_eq!(
            dedupe(formats_from_value(&value)),
            vec![mjpeg(1920, 1080, 30), mjpeg(1920, 1080, 15)]
        );
    }

    #[test]
    fn raw_formats_keep_supported_pixels_only() {
        let ids = Value::Choice(ChoiceValue::Id(Choice(
            pipewire::spa::utils::ChoiceFlags::empty(),
            ChoiceEnum::Enum {
                default: Id(VideoFormat::YUY2.as_raw()),
                alternatives: vec![
                    Id(VideoFormat::YUY2.as_raw()),
                    Id(VideoFormat::NV12.as_raw()),
                    Id(VideoFormat::BGRx.as_raw()),
                ],
            },
        )));
        let value = video_object(
            MediaSubtype::Raw.as_raw(),
            vec![
                Property::new(FormatProperties::VideoFormat.as_raw(), ids),
                Property::new(
                    FormatProperties::VideoSize.as_raw(),
                    Value::Rectangle(size(640, 480)),
                ),
                Property::new(
                    FormatProperties::VideoFramerate.as_raw(),
                    Value::Fraction(rate(30, 1)),
                ),
            ],
        );
        let formats = dedupe(formats_from_value(&value));
        let pixels: Vec<_> = formats.iter().map(|format| format.pixel).collect();
        assert_eq!(pixels, vec![PixelFormat::Yuy2, PixelFormat::Nv12]);
    }

    #[test]
    fn ranges_offer_common_values() {
        let sizes = Value::Choice(ChoiceValue::Rectangle(Choice(
            pipewire::spa::utils::ChoiceFlags::empty(),
            ChoiceEnum::Range {
                default: size(640, 480),
                min: size(320, 240),
                max: size(1280, 720),
            },
        )));
        let rates = Value::Choice(ChoiceValue::Fraction(Choice(
            pipewire::spa::utils::ChoiceFlags::empty(),
            ChoiceEnum::Range {
                default: rate(30, 1),
                min: rate(1, 1),
                max: rate(30, 1),
            },
        )));
        let value = video_object(
            MediaSubtype::Mjpg.as_raw(),
            vec![
                Property::new(FormatProperties::VideoSize.as_raw(), sizes),
                Property::new(FormatProperties::VideoFramerate.as_raw(), rates),
            ],
        );
        let formats = dedupe(formats_from_value(&value));
        assert!(formats.contains(&mjpeg(1280, 720, 30)));
        assert!(formats.contains(&mjpeg(640, 480, 15)));
        assert!(formats.contains(&mjpeg(320, 240, 5)));
        assert!(!formats.contains(&mjpeg(1920, 1080, 30)));
        assert!(!formats.contains(&mjpeg(640, 480, 60)));
    }

    #[test]
    fn other_codecs_and_audio_are_ignored() {
        assert!(formats_from_value(&video_object(MediaSubtype::H264.as_raw(), vec![])).is_empty());
        assert!(formats_from_value(&Value::ValueArray(ValueArray::Int(vec![1]))).is_empty());
    }

    #[test]
    fn camera_pod_round_trips() {
        let format = CameraFormat {
            pixel: PixelFormat::Yuy2,
            width: 640,
            height: 480,
            fps_num: 30,
            fps_den: 1,
        };
        let bytes = camera_format_pod(format).expect("pod");
        assert_eq!(dedupe(formats_from_pod(&bytes)), vec![format]);
        let bytes = camera_format_pod(mjpeg(1280, 720, 30)).expect("pod");
        assert_eq!(formats_from_pod(&bytes), vec![mjpeg(1280, 720, 30)]);
    }

    #[test]
    fn buffers_pod_builds() {
        assert!(!camera_buffers_pod().expect("pod").is_empty());
    }

    #[test]
    fn microphone_pod_builds() {
        assert!(!microphone_format_pod(48000, 2).expect("pod").is_empty());
    }

    #[test]
    fn yuy2_drops_row_padding() {
        // 2x2 pixels, 4 bytes per row, stride 6.
        let src = [1, 2, 3, 4, 9, 9, 5, 6, 7, 8, 9, 9];
        let mut out = Vec::new();
        let planes = [Plane {
            bytes: &src,
            stride: 6,
        }];
        assert!(repack(PixelFormat::Yuy2, 2, 2, &planes, &mut out));
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn nv12_single_block_with_stride() {
        // 4x2: Y rows of 4 with stride 6, then one UV row of 4 with stride 6.
        let src = [
            1, 2, 3, 4, 0, 0, //
            5, 6, 7, 8, 0, 0, //
            10, 11, 12, 13, 0, 0,
        ];
        let mut out = Vec::new();
        let planes = [Plane {
            bytes: &src,
            stride: 6,
        }];
        assert!(repack(PixelFormat::Nv12, 4, 2, &planes, &mut out));
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 12, 13]);
    }

    #[test]
    fn i420_separate_blocks() {
        let y = [1, 2, 3, 4, 5, 6, 7, 8];
        let u = [20, 21];
        let v = [30, 31];
        let mut out = Vec::new();
        let planes = [
            Plane {
                bytes: &y,
                stride: 4,
            },
            Plane {
                bytes: &u,
                stride: 2,
            },
            Plane {
                bytes: &v,
                stride: 2,
            },
        ];
        assert!(repack(PixelFormat::I420, 4, 2, &planes, &mut out));
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8, 20, 21, 30, 31]);
    }

    #[test]
    fn short_buffer_is_rejected() {
        let src = [0u8; 10];
        let mut out = vec![1];
        let planes = [Plane {
            bytes: &src,
            stride: 0,
        }];
        assert!(!repack(PixelFormat::Yuy2, 4, 4, &planes, &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn default_name_from_json() {
        assert_eq!(
            default_device_name(r#"{ "name": "alsa_input.usb-x.analog-stereo" }"#).as_deref(),
            Some("alsa_input.usb-x.analog-stereo")
        );
        assert_eq!(
            default_device_name(r#"{"name":"a\"b"}"#).as_deref(),
            Some("a\"b")
        );
        assert_eq!(default_device_name("{}"), None);
        assert_eq!(default_device_name(r#"{"name":"#), None);
    }
}
