/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;
use std::{fmt, vec};

use image::codecs::{bmp, gif, ico, jpeg, png, webp};
use image::metadata::LoopCount;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageResult, Limits};
use log::debug;

use crate::cur_decoder::RustIcoDecoder;
use crate::{
    CorsStatus, ImageFrame, ImageMetadata, PixelFormat, RasterImage, Repeat,
    rgba8_premultiply_inplace,
};

/// Maximum width or height accepted for a decoded raster image.
const MAX_IMAGE_DIMENSION: u32 = 16_384;

/// Maximum pixel count accepted for a decoded raster image (128 MiB RGBA).
const MAX_IMAGE_PIXELS: u64 = 32 * 1024 * 1024;

/// Maximum decoder allocation budget per image (including animation frames).
const MAX_IMAGE_ALLOC_BYTES: u64 = MAX_IMAGE_PIXELS * 4;

fn image_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC_BYTES);
    limits
}

fn raster_dimensions_allowed(width: u32, height: u32) -> bool {
    width > 0 &&
        height > 0 &&
        width <= MAX_IMAGE_DIMENSION &&
        height <= MAX_IMAGE_DIMENSION &&
        u64::from(width).saturating_mul(u64::from(height)) <= MAX_IMAGE_PIXELS
}

fn dimension_limit_error() -> image::ImageError {
    image::ImageError::Limits(image::error::LimitError::from_kind(
        image::error::LimitErrorKind::DimensionError,
    ))
}

/// Image formats supported by Servo
#[derive(Debug)]
pub enum ImageFormat {
    Gif,
    Jpeg,
    Png,
    WebP,
    Bmp,
    Ico,
    Cur,
}

impl fmt::Display for ImageFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

enum GenericImageDecoder<'a> {
    Apng(Box<png::ApngDecoder<Cursor<&'a [u8]>>>),
    Png(Box<png::PngDecoder<Cursor<&'a [u8]>>>),
    Gif(Box<gif::GifDecoder<Cursor<&'a [u8]>>>),
    Webp(Box<webp::WebPDecoder<Cursor<&'a [u8]>>>),
    Jpeg(Box<jpeg::JpegDecoder<Cursor<&'a [u8]>>>),
    Bmp(Box<bmp::BmpDecoder<Cursor<&'a [u8]>>>),
    Ico(Box<ico::IcoDecoder<Cursor<&'a [u8]>>>),
    Cur(Box<RustIcoDecoder>),
}

impl<'a> std::fmt::Debug for GenericImageDecoder<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Apng(_) => f.debug_tuple("Apng").finish(),
            Self::Png(_) => f.debug_tuple("Png").finish(),
            Self::Gif(_) => f.debug_tuple("Gif").finish(),
            Self::Webp(_) => f.debug_tuple("Webp").finish(),
            Self::Jpeg(_) => f.debug_tuple("Jpeg").finish(),
            Self::Bmp(_) => f.debug_tuple("Bmp").finish(),
            Self::Ico(_) => f.debug_tuple("Ico").finish(),
            Self::Cur(_) => f.debug_tuple("Cur").finish(),
        }
    }
}

/// Notice that we implement methods that are implemented by default. However, these methods are necessary as the default implementation
/// will return not correct defaults.
impl<'a> image::ImageDecoder for GenericImageDecoder<'a> {
    fn dimensions(&self) -> (u32, u32) {
        match self {
            GenericImageDecoder::Apng(_) => {
                unreachable!("Animated image should never go into non-animated values")
            },
            GenericImageDecoder::Png(d) => d.dimensions(),
            GenericImageDecoder::Gif(d) => d.dimensions(),
            GenericImageDecoder::Webp(d) => d.dimensions(),
            GenericImageDecoder::Jpeg(d) => d.dimensions(),
            GenericImageDecoder::Bmp(d) => d.dimensions(),
            GenericImageDecoder::Ico(d) => d.dimensions(),
            GenericImageDecoder::Cur(d) => d.dimensions(),
        }
    }

    fn color_type(&self) -> image::ColorType {
        match self {
            GenericImageDecoder::Apng(_) => {
                unreachable!("Animated image should never go into non-animated values")
            },
            GenericImageDecoder::Png(d) => d.color_type(),
            GenericImageDecoder::Gif(d) => d.color_type(),
            GenericImageDecoder::Webp(d) => d.color_type(),
            GenericImageDecoder::Jpeg(d) => d.color_type(),
            GenericImageDecoder::Bmp(d) => d.color_type(),
            GenericImageDecoder::Ico(d) => d.color_type(),
            GenericImageDecoder::Cur(d) => d.color_type(),
        }
    }

    fn read_image(self, buf: &mut [u8]) -> ImageResult<()>
    where
        Self: Sized,
    {
        match self {
            GenericImageDecoder::Apng(_) => {
                unreachable!("Animated image should never go into non-animated values")
            },
            GenericImageDecoder::Png(d) => d.read_image(buf),
            GenericImageDecoder::Gif(d) => d.read_image(buf),
            GenericImageDecoder::Webp(d) => d.read_image(buf),
            GenericImageDecoder::Jpeg(d) => d.read_image(buf),
            GenericImageDecoder::Bmp(d) => d.read_image(buf),
            GenericImageDecoder::Ico(d) => d.read_image(buf),
            GenericImageDecoder::Cur(d) => d.read_image(buf),
        }
    }

    fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> ImageResult<()> {
        match *self {
            GenericImageDecoder::Apng(_) => {
                unreachable!("Animated image should never go into non-animated values")
            },
            GenericImageDecoder::Png(d) => d.read_image_boxed(buf),
            GenericImageDecoder::Gif(d) => d.read_image_boxed(buf),
            GenericImageDecoder::Webp(d) => d.read_image_boxed(buf),
            GenericImageDecoder::Jpeg(d) => d.read_image_boxed(buf),
            GenericImageDecoder::Bmp(d) => d.read_image_boxed(buf),
            GenericImageDecoder::Ico(d) => d.read_image_boxed(buf),
            GenericImageDecoder::Cur(d) => d.read_image_boxed(buf),
        }
    }

    fn icc_profile(&mut self) -> ImageResult<Option<Vec<u8>>> {
        match self {
            GenericImageDecoder::Apng(_) => {
                unreachable!("Animated image should never go into non-animated values")
            },
            GenericImageDecoder::Png(d) => d.icc_profile(),
            GenericImageDecoder::Gif(d) => d.icc_profile(),
            GenericImageDecoder::Webp(d) => d.icc_profile(),
            GenericImageDecoder::Jpeg(d) => d.icc_profile(),
            GenericImageDecoder::Bmp(d) => d.icc_profile(),
            GenericImageDecoder::Ico(d) => d.icc_profile(),
            GenericImageDecoder::Cur(d) => d.icc_profile(),
        }
    }

    fn exif_metadata(&mut self) -> ImageResult<Option<Vec<u8>>> {
        match self {
            GenericImageDecoder::Apng(_) => {
                unreachable!("Animated image should never go into non-animated values")
            },
            GenericImageDecoder::Png(d) => d.exif_metadata(),
            GenericImageDecoder::Gif(d) => d.exif_metadata(),
            GenericImageDecoder::Webp(d) => d.exif_metadata(),
            GenericImageDecoder::Jpeg(d) => d.exif_metadata(),
            GenericImageDecoder::Bmp(d) => d.exif_metadata(),
            GenericImageDecoder::Ico(d) => d.exif_metadata(),
            GenericImageDecoder::Cur(d) => d.exif_metadata(),
        }
    }

    fn xmp_metadata(&mut self) -> ImageResult<Option<Vec<u8>>> {
        match self {
            GenericImageDecoder::Apng(_) => {
                unreachable!("Animated image should never go into non-animated values")
            },
            GenericImageDecoder::Png(d) => d.xmp_metadata(),
            GenericImageDecoder::Gif(d) => d.xmp_metadata(),
            GenericImageDecoder::Webp(d) => d.xmp_metadata(),
            GenericImageDecoder::Jpeg(d) => d.xmp_metadata(),
            GenericImageDecoder::Bmp(d) => d.xmp_metadata(),
            GenericImageDecoder::Ico(d) => d.xmp_metadata(),
            GenericImageDecoder::Cur(d) => d.xmp_metadata(),
        }
    }

    fn iptc_metadata(&mut self) -> ImageResult<Option<Vec<u8>>> {
        match self {
            GenericImageDecoder::Apng(_) => {
                unreachable!("Animated image should never go into non-animated values")
            },
            GenericImageDecoder::Png(d) => d.iptc_metadata(),
            GenericImageDecoder::Gif(d) => d.iptc_metadata(),
            GenericImageDecoder::Webp(d) => d.iptc_metadata(),
            GenericImageDecoder::Jpeg(d) => d.iptc_metadata(),
            GenericImageDecoder::Bmp(d) => d.iptc_metadata(),
            GenericImageDecoder::Ico(d) => d.iptc_metadata(),
            GenericImageDecoder::Cur(d) => d.iptc_metadata(),
        }
    }
}

/// See documentation on impl `image::ImageDecoder`
impl<'a> AnimationDecoder<'a> for GenericImageDecoder<'a> {
    fn into_frames(self) -> image::Frames<'a> {
        match self {
            GenericImageDecoder::Apng(decoder) => decoder.into_frames(),
            GenericImageDecoder::Gif(decoder) => decoder.into_frames(),
            GenericImageDecoder::Webp(decoder) => decoder.into_frames(),
            _ => unreachable!("Should never decode these images with animated decoder"),
        }
    }

    fn loop_count(&self) -> LoopCount {
        match self {
            GenericImageDecoder::Apng(decoder) => decoder.loop_count(),
            GenericImageDecoder::Gif(decoder) => decoder.loop_count(),
            GenericImageDecoder::Webp(decoder) => decoder.loop_count(),
            _ => unreachable!("Should never decode these images with animated decoder"),
        }
    }
}

#[derive(Debug)]
/// Servo Default Image decoder using image-rs and rust-ico for decoding.
pub(crate) struct DefaultImageDecoder<'a> {
    decoder: GenericImageDecoder<'a>,
}

/// Main Image decoder trait.
pub(crate) trait ServoImageDecoder<'a>: Sized + std::fmt::Debug {
    /// Create a decoder for a `format` from a `buffer`.
    fn make_decoder(format: ImageFormat, buffer: &'a [u8]) -> ImageResult<Self>;
    fn is_animated(&self) -> bool;
    /// Return the created decoder in `impl ImageDecoder`
    fn decoder(self) -> impl ImageDecoder;
    /// Return the created decoder in `impl AnimationDecoder` if animated.
    fn animated_decoder(self) -> impl AnimationDecoder<'a>;
}

fn checked_decoder<D: ImageDecoder>(mut decoder: D) -> ImageResult<D> {
    let mut limits = image_limits();
    let (width, height) = decoder.dimensions();
    if !raster_dimensions_allowed(width, height) {
        return Err(dimension_limit_error());
    }
    limits.check_dimensions(width, height)?;
    let rgba_bytes = (u64::from(width) * u64::from(height)).saturating_mul(4);
    limits.reserve(rgba_bytes.max(decoder.total_bytes()))?;
    decoder.set_limits(limits)?;
    Ok(decoder)
}

impl<'a> ServoImageDecoder<'a> for DefaultImageDecoder<'a> {
    fn make_decoder(format: ImageFormat, buffer: &'a [u8]) -> ImageResult<Self> {
        let reader = Cursor::new(buffer);
        // TODO: We should allow for passing in optional limits, ie. size limits.
        // Limits can be set for a particular image being decoded.
        // For example, cursor icons have smaller size limit
        let decoder = match format {
            ImageFormat::Png => {
                let limits = image_limits();
                let png_decoder = checked_decoder(png::PngDecoder::with_limits(reader, limits)?)?;
                if png_decoder.is_apng()? {
                    let decoder = png_decoder.apng()?;
                    GenericImageDecoder::Apng(Box::new(decoder))
                } else {
                    GenericImageDecoder::Png(Box::new(png_decoder))
                }
            },
            ImageFormat::Gif => {
                GenericImageDecoder::Gif(Box::new(checked_decoder(gif::GifDecoder::new(reader)?)?))
            },
            ImageFormat::WebP => GenericImageDecoder::Webp(Box::new(checked_decoder(
                webp::WebPDecoder::new(reader)?,
            )?)),
            ImageFormat::Jpeg => GenericImageDecoder::Jpeg(Box::new(checked_decoder(
                jpeg::JpegDecoder::new(reader)?,
            )?)),
            ImageFormat::Bmp => {
                GenericImageDecoder::Bmp(Box::new(checked_decoder(bmp::BmpDecoder::new(reader)?)?))
            },
            ImageFormat::Ico => {
                GenericImageDecoder::Ico(Box::new(checked_decoder(ico::IcoDecoder::new(reader)?)?))
            },
            ImageFormat::Cur => {
                GenericImageDecoder::Cur(Box::new(checked_decoder(RustIcoDecoder::new(buffer)?)?))
            },
        };
        Ok(DefaultImageDecoder { decoder })
    }

    fn is_animated(&self) -> bool {
        match &self.decoder {
            GenericImageDecoder::Apng(_) | GenericImageDecoder::Gif(_) => true,
            GenericImageDecoder::Webp(decoder) => decoder.has_animation(),
            GenericImageDecoder::Png(_)
            | GenericImageDecoder::Jpeg(_)
            | GenericImageDecoder::Bmp(_)
            | GenericImageDecoder::Ico(_) => false,
            GenericImageDecoder::Cur(_) => false,
        }
    }

    fn decoder(self) -> impl ImageDecoder {
        self.decoder
    }

    fn animated_decoder(self) -> impl AnimationDecoder<'a> {
        self.decoder
    }
}

pub(crate) fn decode_static_image(
    cors_status: CorsStatus,
    mut image_decoder: impl ImageDecoder,
) -> Option<RasterImage> {
    let orientation = image_decoder.orientation();

    let Ok(mut dynamic_image) = DynamicImage::from_decoder(image_decoder) else {
        debug!("Image decoding error");
        return None;
    };

    if let Ok(orientation) = orientation {
        dynamic_image.apply_orientation(orientation);
    }

    // Without an alpha channel every pixel is opaque, so premultiplying would change nothing.
    let has_alpha = dynamic_image.color().has_alpha();
    let mut rgba = dynamic_image.into_rgba8();

    // Store pre-multiplied data as that prevents having to do conversions of the data at later
    // times. This does cause an issue with some canvas APIs. See:
    // https://github.com/servo/servo/issues/40257
    let is_opaque = !has_alpha || rgba8_premultiply_inplace(&mut rgba);

    let frame = ImageFrame {
        delay: None,
        byte_range: 0..rgba.len(),
        width: rgba.width(),
        height: rgba.height(),
    };
    Some(RasterImage {
        metadata: ImageMetadata {
            width: rgba.width(),
            height: rgba.height(),
        },
        format: PixelFormat::RGBA8,
        frames: vec![frame],
        bytes: Arc::new(rgba.into_vec()),
        id: None,
        cors_status,
        load_time: None,
        is_opaque,
        loop_count: None,
    })
}

pub(crate) fn decode_animated_image<'a, T>(
    cors_status: CorsStatus,
    animated_image_decoder: T,
) -> Option<RasterImage>
where
    T: AnimationDecoder<'a>,
{
    let loop_count = match animated_image_decoder.loop_count() {
        LoopCount::Finite(repeat_time) => Repeat::Finite(repeat_time),
        LoopCount::Infinite => Repeat::Infinite,
    };
    collect_animation(
        cors_status,
        loop_count,
        animated_image_decoder.into_frames(),
        image_limits(),
    )
}

fn collect_animation(
    cors_status: CorsStatus,
    loop_count: Repeat,
    decoded_frames: impl Iterator<Item = ImageResult<image::Frame>>,
    mut limits: Limits,
) -> Option<RasterImage> {
    let mut bytes = Vec::new();
    let mut frames = Vec::new();
    let mut canvas = None;
    let mut is_opaque = true;
    for result in decoded_frames {
        // Stop polling the codec on its first error and discard the incomplete image.
        let mut decoded = result.ok()?;
        let (width, height) = decoded.buffer().dimensions();
        // These codecs return complete, composited canvases. WebRender uses the
        // same descriptor dimensions for every frame in the shared buffer.
        if !raster_dimensions_allowed(width, height) ||
            decoded.left() != 0 ||
            decoded.top() != 0 ||
            canvas.is_some_and(|size| size != (width, height))
        {
            return None;
        }
        canvas = Some((width, height));
        let length = decoded.buffer().len();
        limits.reserve_usize(length).ok()?;
        limits.reserve_usize(size_of::<ImageFrame>()).ok()?;
        bytes.try_reserve(length).ok()?;
        frames.try_reserve(1).ok()?;
        let start = bytes.len();
        is_opaque = rgba8_premultiply_inplace(decoded.buffer_mut()) && is_opaque;
        bytes.extend_from_slice(decoded.buffer());
        frames.push(ImageFrame {
            byte_range: start..bytes.len(),
            delay: Some(Duration::from(decoded.delay())),
            width,
            height,
        });
    }
    let (width, height) = canvas?;
    Some(RasterImage {
        metadata: ImageMetadata { width, height },
        cors_status,
        load_time: None,
        frames,
        id: None,
        format: PixelFormat::RGBA8,
        bytes: Arc::new(bytes),
        is_opaque,
        loop_count: Some(loop_count),
    })
}

#[cfg(test)]
mod tests {
    use image::{Frame, Rgba, RgbaImage};

    use super::*;

    fn frame(width: u32, value: u8) -> Frame {
        Frame::new(RgbaImage::from_pixel(width, 1, Rgba([value, 0, 0, 255])))
    }

    #[test]
    fn built_in_raster_formats_decode_small_images_and_reject_incomplete_headers() {
        let pixels =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([32, 64, 96, 255])));
        for format in [
            image::ImageFormat::Png,
            image::ImageFormat::Jpeg,
            image::ImageFormat::Gif,
            image::ImageFormat::WebP,
            image::ImageFormat::Bmp,
            image::ImageFormat::Ico,
        ] {
            let mut encoded = Cursor::new(Vec::new());
            if format == image::ImageFormat::Jpeg {
                DynamicImage::ImageRgb8(pixels.to_rgb8())
                    .write_to(&mut encoded, format)
                    .unwrap();
            } else {
                pixels.write_to(&mut encoded, format).unwrap();
            }
            let encoded = encoded.into_inner();
            let image = crate::load_from_memory(&encoded, CorsStatus::Unsafe)
                .unwrap_or_else(|| panic!("decode {format:?}"));
            assert_eq!((image.metadata.width, image.metadata.height), (16, 16));
            assert_eq!(image.bytes.len(), 16 * 16 * 4);
            assert!(
                crate::load_from_memory(&encoded[..6], CorsStatus::Unsafe).is_none(),
                "{format:?}"
            );
        }
    }

    #[test]
    fn cursor_directory_decodes_a_small_image_and_checks_its_budget() {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 2, Rgba([7, 9, 13, 255])));
        let mut encoded = Cursor::new(Vec::new());
        image
            .write_to(&mut encoded, image::ImageFormat::Ico)
            .unwrap();
        let mut bytes = encoded.into_inner();
        bytes[2..4].copy_from_slice(&2u16.to_le_bytes());
        bytes[10..14].fill(0);
        let raster = crate::load_from_memory(&bytes, CorsStatus::Unsafe).unwrap();
        assert_eq!((raster.metadata.width, raster.metadata.height), (2, 2));
        assert_eq!(raster.first_frame().bytes, [7, 9, 13, 255].repeat(4));
        bytes[4..6].copy_from_slice(&257u16.to_le_bytes());
        assert!(RustIcoDecoder::new(&bytes).is_err());
        bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
        bytes[14..18].copy_from_slice(&(4 * 1024 * 1024 + 1u32).to_le_bytes());
        assert!(RustIcoDecoder::new(&bytes).is_err());
    }

    #[test]
    fn gif_decoding_preserves_both_composited_frames_and_offsets() {
        let mut data = Vec::new();
        {
            let mut gif = gif::GifEncoder::new(&mut data);
            gif.encode_frames([frame(2, 255), frame(2, 0)]).unwrap();
        }
        let image = crate::load_from_memory(&data, CorsStatus::Unsafe).unwrap();
        assert_eq!((image.metadata.width, image.metadata.height), (2, 1));
        assert_eq!(image.frames.len(), 2);
        assert_eq!(image.frames[0].byte_range, 0..8);
        assert_eq!(image.frames[1].byte_range, 8..16);
        assert_eq!(&image.bytes[..4], &[255, 0, 0, 255]);
        assert_eq!(&image.bytes[8..12], &[0, 0, 0, 255]);
    }

    #[test]
    fn animation_budget_accounts_for_all_pixels_and_frame_records() {
        let total = 2 * (8 + size_of::<ImageFrame>()) as u64;
        for (budget, expected) in [(total, true), (total - 1, false)] {
            let mut limits = Limits::default();
            limits.max_alloc = Some(budget);
            let result = collect_animation(
                CorsStatus::Unsafe,
                Repeat::Infinite,
                [Ok(frame(2, 1)), Ok(frame(2, 2))].into_iter(),
                limits,
            );
            assert_eq!(result.is_some(), expected);
        }
    }

    #[test]
    fn image_dimensions_and_alloc_budget_are_bounded() {
        assert!(raster_dimensions_allowed(1, 1));
        assert!(raster_dimensions_allowed(MAX_IMAGE_DIMENSION, 1));
        assert!(!raster_dimensions_allowed(0, 1));
        assert!(!raster_dimensions_allowed(MAX_IMAGE_DIMENSION + 1, 1));
        assert!(!raster_dimensions_allowed(1, MAX_IMAGE_DIMENSION + 1));
        let limits = image_limits();
        assert_eq!(limits.max_image_width, Some(MAX_IMAGE_DIMENSION));
        assert_eq!(limits.max_image_height, Some(MAX_IMAGE_DIMENSION));
        assert_eq!(limits.max_alloc, Some(MAX_IMAGE_ALLOC_BYTES));
        assert!(MAX_IMAGE_ALLOC_BYTES <= 256 * 1024 * 1024);
    }

    #[test]
    fn partial_or_mismatched_animation_is_discarded() {
        let interrupted = image::ImageError::IoError(std::io::ErrorKind::UnexpectedEof.into());
        let offset = Frame::from_parts(
            frame(2, 1).into_buffer(),
            1,
            0,
            image::Delay::from_numer_denom_ms(10, 1),
        );
        for next in [Err(interrupted), Ok(frame(3, 2)), Ok(offset)] {
            assert!(
                collect_animation(
                    CorsStatus::Unsafe,
                    Repeat::Infinite,
                    [Ok(frame(2, 1)), next].into_iter(),
                    Limits::default(),
                )
                .is_none()
            );
        }
    }
}
