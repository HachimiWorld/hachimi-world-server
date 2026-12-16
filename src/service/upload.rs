use crate::common;
use crate::service::upload::ValidationError::{InvalidImage, UnsupportedFormat};
use crate::web::result::{CommonError, WebError};
use crate::web::state::AppState;
use anyhow::{anyhow, Context};
use axum::extract::{Multipart, State};
use bytes::Bytes;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader};
use metrics::histogram;
use redis::aio::ConnectionManager;
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::time::Instant;
use tracing::info;

#[derive(thiserror::Error, Debug)]
pub enum ValidationError {
    #[error("invalid image")]
    InvalidImage,
    #[error("the image format is unsupported")]
    UnsupportedFormat,
}

pub async fn validate_image_and_get_ext<'a>(bytes: Bytes) -> Result<&'a str, ValidationError> {
    let start = std::time::Instant::now();

    let format = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| InvalidImage)?
        .format()
        .ok_or_else(|| InvalidImage)?;

    let format_ext = match format {
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Avif => {
            format.extensions_str().first().ok_or_else(|| UnsupportedFormat)?
        }
        _ => Err(UnsupportedFormat)?
    };

    histogram!("image_validation_duration_secs").record(start.elapsed().as_secs_f64());

    Ok(format_ext)
}

#[derive(Debug, Copy, Clone)]
pub enum ResizeType {
    Crop, Fit, Exact
}

/// Max width/height for stored song covers (WebP and derived JPEG).
/// @since 261216
pub const SONG_COVER_MAX_SIDE: u32 = 1024;
/// WebP encoding quality for primary song covers.
/// @since 261216
pub const SONG_COVER_WEBP_QUALITY: f32 = 90.0;
/// Baseline JPEG encoding quality for derived song covers (`{key}.jpg`).
/// @since 261216
pub const SONG_COVER_JPEG_QUALITY: u8 = 85;

/// Derives the R2 object key for a cover's companion JPEG (`{primary_key}.jpg`).
/// @since 261216
pub fn derived_jpeg_key(primary_key: &str) -> String {
    format!("{primary_key}.jpg")
}

/// Primary WebP and derived JPEG song cover ready to upload to R2.
/// @since 261216
pub struct PreparedSongCover {
    pub webp: Vec<u8>,
    pub jpeg: Vec<u8>,
    pub key: String,
    pub jpeg_key: String,
}

fn decode_and_resize(
    w: u32,
    h: u32,
    bytes: &[u8],
    resize_type: ResizeType,
) -> anyhow::Result<DynamicImage> {
    let image = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .decode()?;
    // Convert to rgb8/rgba8 if needed because the webp encoder only supports rgb8/rgba8
    let image = match image {
        x @ DynamicImage::ImageRgb8(_) => x,
        x @ DynamicImage::ImageRgba8(_) => x,
        x => {
            info!("Converting image to rgb8");
            DynamicImage::ImageRgb8(x.into_rgb8())
        }
    };
    if image.width() > w || image.height() > h {
        Ok(match resize_type {
            ResizeType::Crop => image.resize_to_fill(w, h, FilterType::Lanczos3),
            ResizeType::Fit | ResizeType::Exact => image.resize(w, h, FilterType::Lanczos3),
        })
    } else {
        Ok(image)
    }
}

fn to_opaque_rgb8(img: &DynamicImage) -> image::RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = image::RgbImage::new(w, h);
    for (dst, src) in rgb.pixels_mut().zip(rgba.pixels()) {
        let a = src[3] as u16;
        if a == 255 {
            *dst = image::Rgb([src[0], src[1], src[2]]);
        } else {
            let inv = 255 - a;
            let blend = |c: u8| -> u8 { ((c as u16 * a + 255 * inv + 127) / 255) as u8 };
            *dst = image::Rgb([blend(src[0]), blend(src[1]), blend(src[2])]);
        }
    }
    rgb
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let rgb = to_opaque_rgb8(img);
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(&rgb)?;
    Ok(out)
}

pub fn scale_down_to_webp(
    w: u32,
    h: u32,
    bytes: Bytes,
    resize_type: ResizeType,
    quality: f32
) -> anyhow::Result<Vec<u8>> {
    let start = Instant::now();
    let len = bytes.len();
    let resized = decode_and_resize(w, h, &bytes, resize_type)?;

    let webp_encoder = webp::Encoder::from_image(&resized).map_err(|_| anyhow!("Failed to encode image to webp"))?;
    let webp = webp_encoder.encode(quality);

    info!("Image scale down to webp took {:?}, size from {} to {}", start.elapsed(), len, webp.len());
    histogram!("image_scale_down_to_webp_duration_secs").record(start.elapsed().as_secs_f64());
    Ok(webp.to_vec())
}

/// Decodes and scales an uploaded song cover once, encoding both the primary WebP
/// (`images/cover/{sha1}.webp`) and its derived baseline JPEG (`{key}.jpg`).
/// @since 261216
pub fn prepare_song_cover(bytes: Bytes) -> anyhow::Result<PreparedSongCover> {
    let start = Instant::now();
    let len = bytes.len();
    let resized = decode_and_resize(SONG_COVER_MAX_SIDE, SONG_COVER_MAX_SIDE, &bytes, ResizeType::Fit)?;

    let webp_encoder =
        webp::Encoder::from_image(&resized).map_err(|_| anyhow!("Failed to encode image to webp"))?;
    let webp = webp_encoder.encode(SONG_COVER_WEBP_QUALITY).to_vec();
    let jpeg = encode_jpeg(&resized, SONG_COVER_JPEG_QUALITY)?;

    let sha1 = openssl::sha::sha1(&webp);
    let key = format!("images/cover/{}.webp", hex::encode(sha1));
    let jpeg_key = derived_jpeg_key(&key);

    info!(
        "Prepared song cover in {:?}, origin={}B webp={}B jpeg={}B",
        start.elapsed(),
        len,
        webp.len(),
        jpeg.len()
    );
    histogram!("song_cover_prepare_duration_secs").record(start.elapsed().as_secs_f64());

    Ok(PreparedSongCover {
        webp,
        jpeg,
        key,
        jpeg_key,
    })
}

/// Re-encodes a stored cover image (e.g. primary `.webp` from R2) into the derived JPEG format
/// (`Fit <= 1024x1024`, quality 85).
/// @since 261216
pub fn transcode_cover_to_derived_jpeg(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let resized = decode_and_resize(SONG_COVER_MAX_SIDE, SONG_COVER_MAX_SIDE, bytes, ResizeType::Fit)?;
    encode_jpeg(&resized, SONG_COVER_JPEG_QUALITY)
}

/// Re-encodes an image as a JPEG that fits TypeSafe's limits for images: each side between 256
/// and 1568 pixels and at least 280 × 280 in area. Small images are scaled up; images too thin to
/// fit both limits are padded with white.
/// @since 261018
pub fn to_content_check_jpeg(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    const MIN: u32 = 280;
    const MAX: u32 = 1568;
    let img = image::load_from_memory(bytes)?.to_rgb8();
    let (w, h) = img.dimensions();
    let (short, long) = (w.min(h) as f64, w.max(h) as f64);
    // Fit the long side first, then grow the short side if that still allows the long side to fit
    let mut scale = (MAX as f64 / long).min(1.0);
    if short * scale < MIN as f64 {
        scale = (MIN as f64 / short).min(MAX as f64 / long);
    }
    let (nw, nh) = (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1));
    let resized = image::imageops::resize(&img, nw, nh, FilterType::Lanczos3);
    let (cw, ch) = (nw.max(MIN), nh.max(MIN));
    let canvas = if (cw, ch) == (nw, nh) {
        resized
    } else {
        let mut canvas = image::RgbImage::from_pixel(cw, ch, image::Rgb([255, 255, 255]));
        image::imageops::overlay(&mut canvas, &resized, ((cw - nw) / 2) as i64, ((ch - nh) / 2) as i64);
        canvas
    };
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90).encode_image(&canvas)?;
    Ok(out)
}


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadedImageTempData {
    pub module_type: String,
    pub url: String,
    pub size: usize,
    pub format: String
}

#[derive(Debug)]
pub struct ImageProcessOptions {
    pub max_width: u32,
    pub max_height: u32,
    pub resize_type: ResizeType,
    pub quality: f32,
}

impl ImageProcessOptions {
    pub fn default_cover() -> Self {
        ImageProcessOptions {
            max_width: 1024,
            max_height: 1024,
            resize_type: ResizeType::Fit,
            quality: 90f32,
        }
    }

    pub fn default_avatar() -> Self {
        ImageProcessOptions {
            max_width: 256,
            max_height: 256,
            resize_type: ResizeType::Crop,
            quality: 80f32,
        }
    }
}

pub async fn upload_cover_image_as_temp_id(
    module_type: &str,
    mut state: State<AppState>,
    mut multipart: Multipart,
    max_size: usize,
    options: ImageProcessOptions,
) -> Result<String, WebError<CommonError>> {
    let data_field = multipart
        .next_field()
        .await?
        .with_context(|| "No data field found")?;
    let bytes = data_field.bytes().await?;

    // Validate image
    if bytes.len() > max_size {
        Err(common!("image_too_large", "Image size too large"))?;
    }

    let webp = scale_down_to_webp(options.max_width, options.max_height, bytes.clone(), options.resize_type, options.quality)
        .map_err(|_| common!("invalid_image", "The image is not supported"))?;

    // Upload image
    let sha1 = openssl::sha::sha1(&webp);
    let filename = format!("images/{}/{}.webp", module_type, hex::encode(sha1));
    let result = state.file_host.upload(webp.into(), &filename).await?;
    let temp_id = uuid::Uuid::new_v4().to_string();
    let temp_data = UploadedImageTempData {
        module_type: module_type.to_string(),
        url: result.public_url,
        size: bytes.len(),
        format: "webp".to_string(),
    };
    let temp_data_json = serde_json::to_string(&temp_data)?;

    let _: () = state.redis_conn
        .set_ex(build_image_temp_key(module_type, &temp_id), temp_data_json, 3600)
        .await?;

    Ok(temp_id)
}

pub async fn retrieve_from_temp_id(
    redis: &mut ConnectionManager,
    module_type: &str,
    temp_id: &str,
) -> anyhow::Result<Option<UploadedImageTempData>> {
    let key = build_image_temp_key(module_type, temp_id);
    let value: Option<String> = redis.get(key).await?;
    if let Some(v) = value {
        let data: UploadedImageTempData = serde_json::from_str(&v)?;
        Ok(Some(data))
    } else {
        Ok(None)
    }
}

fn build_image_temp_key(module_type: &str, temp_id: &str) -> String {
    let key = format!("upload:image:{}:{}", module_type, temp_id);
    key
}

#[cfg(test)]
mod tests {
    use crate::service::upload::{scale_down_to_webp, to_content_check_jpeg, ResizeType};
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb};
    use std::io::Cursor;

    /// Generate a test image in any format as raw bytes.
    fn make_test_image(w: u32, h: u32, format: ImageFormat) -> Vec<u8> {
        let img: ImageBuffer<Rgb<u8>, _> = ImageBuffer::from_fn(w, h, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        });
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), format).unwrap();
        buf
    }

    #[test]
    fn test_scale_down_no_resize_needed() {
        let png = make_test_image(100, 100, ImageFormat::Png);
        let webp = scale_down_to_webp(200, 200, png.into(), ResizeType::Fit, 90.0).unwrap();

        // Output should be valid WebP (starts with "RIFF" magic)
        assert!(webp.len() > 12);
        assert_eq!(&webp[0..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
    }

    #[test]
    fn test_scale_down_resize_triggered() {
        let png = make_test_image(800, 600, ImageFormat::Png);
        let webp = scale_down_to_webp(400, 300, png.into(), ResizeType::Fit, 90.0).unwrap();

        assert!(webp.len() > 12);
        assert_eq!(&webp[0..4], b"RIFF");
    }

    #[test]
    fn test_scale_down_rgb48be() {
        // 16-bit deep color images must be converted to RGB8 first
        let img = DynamicImage::ImageRgb16(
            ImageBuffer::from_fn(64, 64, |x, y| {
                image::Rgb([((x * 256) % 65536) as u16, ((y * 256) % 65536) as u16, 32768])
            })
        );
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();

        let webp = scale_down_to_webp(128, 128, png.into(), ResizeType::Fit, 95.0).unwrap();
        assert_eq!(&webp[0..4], b"RIFF");
    }

    #[test]
    fn test_scale_down_quality_affects_size() {
        let png = make_test_image(400, 300, ImageFormat::Png);
        let low_q  = scale_down_to_webp(400, 300, png.clone().into(), ResizeType::Fit, 10.0).unwrap();
        let high_q = scale_down_to_webp(400, 300, png.into(), ResizeType::Fit, 99.0).unwrap();

        // Lower quality should produce smaller output
        assert!(low_q.len() < high_q.len());
    }

    #[test]
    fn test_scale_down_invalid_bytes() {
        let result = scale_down_to_webp(100, 100, vec![0u8; 10].into(), ResizeType::Fit, 90.0);
        assert!(result.is_err());
    }

    fn dimensions_of(jpeg: &[u8]) -> (u32, u32) {
        let img = image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg).unwrap();
        (img.width(), img.height())
    }

    #[test]
    fn test_content_check_jpeg_fits_typesafe_limits() {
        // An avatar, 256 × 256, is scaled up to the minimum area
        let avatar = scale_down_to_webp(256, 256, make_test_image(600, 400, ImageFormat::Png).into(), ResizeType::Crop, 80.0).unwrap();
        assert_eq!(dimensions_of(&to_content_check_jpeg(&avatar).unwrap()), (280, 280));

        // A large image is scaled down to fit the long side
        assert_eq!(dimensions_of(&to_content_check_jpeg(&make_test_image(3136, 1000, ImageFormat::Png)).unwrap()), (1568, 500));

        // A thin image is padded to the minimum
        assert_eq!(dimensions_of(&to_content_check_jpeg(&make_test_image(2000, 100, ImageFormat::Png)).unwrap()), (1568, 280));

        assert!(to_content_check_jpeg(&[0u8; 10]).is_err());
    }

    #[test]
    fn test_derived_jpeg_key() {
        assert_eq!(
            super::derived_jpeg_key("images/cover/deadbeef.webp"),
            "images/cover/deadbeef.webp.jpg"
        );
        assert_eq!(
            super::derived_jpeg_key("images/cover/legacy.png"),
            "images/cover/legacy.png.jpg"
        );
    }

    #[test]
    fn test_prepare_song_cover_resizes_and_derives_matching_jpeg() {
        let png = make_test_image(1600, 800, ImageFormat::Png);
        let prepared = super::prepare_song_cover(png.into()).unwrap();

        let expected_sha1 = hex::encode(openssl::sha::sha1(&prepared.webp));
        assert_eq!(prepared.key, format!("images/cover/{expected_sha1}.webp"));
        assert_eq!(prepared.jpeg_key, format!("{}.jpg", prepared.key));

        let webp_img = image::load_from_memory_with_format(&prepared.webp, ImageFormat::WebP).unwrap();
        assert_eq!((webp_img.width(), webp_img.height()), (1024, 512));
        assert_eq!(dimensions_of(&prepared.jpeg), (1024, 512));
    }

    #[test]
    fn test_prepare_song_cover_does_not_upscale_small_image() {
        let png = make_test_image(200, 150, ImageFormat::Png);
        let prepared = super::prepare_song_cover(png.into()).unwrap();

        let webp_img = image::load_from_memory_with_format(&prepared.webp, ImageFormat::WebP).unwrap();
        assert_eq!((webp_img.width(), webp_img.height()), (200, 150));
        assert_eq!(dimensions_of(&prepared.jpeg), (200, 150));
    }

    #[test]
    fn test_prepare_song_cover_flattens_transparency_on_white() {
        let img = DynamicImage::ImageRgba8(ImageBuffer::from_fn(64, 64, |x, _| {
            if x < 32 {
                image::Rgba([0, 0, 0, 0])
            } else {
                image::Rgba([20, 40, 200, 255])
            }
        }));
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();

        let prepared = super::prepare_song_cover(png.into()).unwrap();
        let jpeg_rgb = image::load_from_memory_with_format(&prepared.jpeg, ImageFormat::Jpeg)
            .unwrap()
            .to_rgb8();
        let transparent_px = jpeg_rgb.get_pixel(8, 32);
        assert!(
            transparent_px[0] >= 250 && transparent_px[1] >= 250 && transparent_px[2] >= 250,
            "expected white background for transparent pixels, got {:?}",
            transparent_px
        );
    }

    #[test]
    fn test_transcode_cover_to_derived_jpeg_from_webp_and_invalid_bytes() {
        let png = make_test_image(1200, 600, ImageFormat::Png);
        let prepared = super::prepare_song_cover(png.into()).unwrap();

        let derived = super::transcode_cover_to_derived_jpeg(&prepared.webp).unwrap();
        assert_eq!(dimensions_of(&derived), (1024, 512));
        assert!(super::transcode_cover_to_derived_jpeg(&[0u8; 10]).is_err());
    }
}
