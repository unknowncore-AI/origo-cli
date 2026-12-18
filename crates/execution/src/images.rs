//! Bounded model-facing previews. Original files remain in the workspace; their
//! URI and digest identify the source independently of the derived data URL.
use crate::{storage, ExecutionError, Result, Workspace};
use aros_protocol::{AssetRef, ImageReadResult};
use base64::Engine;
use image::codecs::{
    jpeg::JpegDecoder, jpeg::JpegEncoder, png::PngDecoder, png::PngEncoder, webp::WebPDecoder,
};
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, Limits};
use std::io::{self, Cursor, Read, Write};
use crate::workspace_uri;

pub const DEFAULT_IMAGE_MAX_DIMENSION: u32 = 1600;
pub const DEFAULT_IMAGE_MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

/// Resource policy for one preview read. Pixel and application-buffer checks
/// happen before full decoding; codec allocation limits add another boundary.
/// Codec scratch allocations are best-effort upstream limits, not an OS RSS cap.
#[derive(Clone, Copy, Debug)]
pub struct ImageReadLimits {
    pub max_source_bytes: u64,
    pub max_source_pixels: u64,
    pub max_decoded_bytes: u64,
}

impl Default for ImageReadLimits {
    fn default() -> Self {
        Self {
            max_source_bytes: 32 * 1024 * 1024,
            max_source_pixels: 32_000_000,
            max_decoded_bytes: 256 * 1024 * 1024,
        }
    }
}

impl Workspace {
    /// Read PNG/JPEG/WebP and return a bounded PNG/JPEG data URL. Dimensions refer
    /// to the oriented preview; max_output_bytes counts encoded bytes before
    /// base64. No upscaling or source-file writes occur.
    pub fn read_image(
        &self,
        path: &str,
        max_dimension: u32,
        max_output_bytes: usize,
    ) -> Result<ImageReadResult> {
        self.read_image_with_limits(
            path,
            max_dimension,
            max_output_bytes,
            &ImageReadLimits::default(),
        )
    }

    pub fn read_image_with_limits(
        &self,
        path: &str,
        max_dimension: u32,
        max_output_bytes: usize,
        limits: &ImageReadLimits,
    ) -> Result<ImageReadResult> {
        if max_dimension == 0
            || max_output_bytes == 0
            || limits.max_source_bytes == 0
            || limits.max_source_pixels == 0
            || limits.max_decoded_bytes == 0
        {
            return Err(invalid("image dimensions and byte/pixel limits must be positive; defaults are 1600 pixels and 2 MiB output"));
        }
        let file = self.open_read(path)?;
        if file.metadata()?.len() > limits.max_source_bytes {
            return Err(source_limit(limits.max_source_bytes));
        }
        // Read a bounded immutable compressed snapshot from the same validated
        // descriptor; the digest and decoder therefore consume identical bytes.
        let mut source = Vec::new();
        file.take(limits.max_source_bytes.saturating_add(1))
            .read_to_end(&mut source)?;
        if source.len() as u64 > limits.max_source_bytes {
            return Err(source_limit(limits.max_source_bytes));
        }
        let format = image::guess_format(&source).map_err(|_| {
            invalid("unrecognized image; export a PNG, JPEG or WebP file before read_image")
        })?;
        if !matches!(
            format,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
        ) {
            return Err(invalid("read_image supports PNG, JPEG and WebP; render other formats to one of these first"));
        }
        let mut decoder_limits = Limits::default();
        decoder_limits.max_image_width = Some(limits.max_source_pixels.min(u32::MAX as u64) as u32);
        decoder_limits.max_image_height = decoder_limits.max_image_width;
        decoder_limits.max_alloc = Some(limits.max_decoded_bytes);
        let mut decoder = header_decoder(&source, format, decoder_limits.clone())?;
        let (width, height) = decoder.dimensions();
        let pixels = u64::from(width) * u64::from(height);
        if width == 0 || height == 0 || pixels > limits.max_source_pixels {
            return Err(invalid(&format!("image header is {width}x{height} ({pixels} pixels), exceeding the {} pixel limit; crop/downsample the source or increase ImageReadLimits", limits.max_source_pixels)));
        }
        let decoded_bytes = decoder.total_bytes();
        // Covers an orientation copy plus conversion/thumbnail buffers. Decoder
        // scratch is additionally constrained where supported by each codec.
        let working_bytes = decoded_bytes
            .saturating_mul(2)
            .saturating_add(pixels.saturating_mul(8));
        if working_bytes > limits.max_decoded_bytes {
            return Err(invalid(&format!("image needs {decoded_bytes} decoded bytes and a {working_bytes} byte conversion budget, exceeding the {} byte decoded limit; crop/downsample the source or increase ImageReadLimits", limits.max_decoded_bytes)));
        }
        decoder_limits.reserve(decoded_bytes).map_err(codec_error)?;
        decoder.set_limits(decoder_limits).map_err(codec_error)?;
        let orientation = decoder.orientation().map_err(codec_error)?;
        let mut decoded = DynamicImage::from_decoder(decoder).map_err(codec_error)?;
        decoded.apply_orientation(orientation);
        let original_size = (decoded.width(), decoded.height());
        let mut preview = DynamicImage::ImageRgba8(decoded.into_rgba8());
        if preview.width().max(preview.height()) > max_dimension {
            preview = preview.thumbnail(max_dimension, max_dimension);
        }
        let (encoded, media_type) = loop {
            let transparent = preview
                .as_rgba8()
                .expect("RGBA preview")
                .pixels()
                .any(|pixel| pixel[3] != 255);
            let prefer_png = format != ImageFormat::Jpeg || transparent;
            if prefer_png {
                if let Some(bytes) = encode_png(&preview, max_output_bytes)? {
                    break (bytes, "image/png");
                }
            }
            if !transparent {
                if let Some(bytes) = encode_jpeg(&preview, max_output_bytes)? {
                    break (bytes, "image/jpeg");
                }
            }
            if preview.width() == 1 && preview.height() == 1 {
                return Err(invalid(&format!("max_output_bytes={max_output_bytes} cannot hold even a 1x1 image; increase the encoded output limit")));
            }
            // Preserve aspect ratio and keep each retry strictly smaller. The
            // integer thumbnail algorithm needs only its destination buffer.
            let dimension =
                (u64::from(preview.width().max(preview.height())) * 3 / 4).max(1) as u32;
            preview = preview.thumbnail(dimension, dimension);
        };
        let digest = storage::sha256(&encoded);
        let mut uri = format!("data:{media_type};base64,");
        base64::engine::general_purpose::STANDARD.encode_string(&encoded, &mut uri);
        let source_digest = storage::sha256(&source);
        let source_uri = workspace_uri(path);
        Ok(ImageReadResult {
            path: path.into(),
            original: AssetRef {
                asset_id: format!("workspace:{source_digest}"),
                uri: source_uri,
                media_type: source_media_type(format).into(),
                sha256: Some(source_digest),
                size_bytes: Some(source.len() as u64),
            },
            image: AssetRef {
                asset_id: format!("image:{digest}"),
                uri,
                media_type: media_type.into(),
                sha256: Some(digest),
                size_bytes: Some(encoded.len() as u64),
            },
            width: preview.width(),
            height: preview.height(),
            resized: original_size != (preview.width(), preview.height()),
        })
    }
}

/// Constructors read container headers, not pixel buffers. PNG receives its
/// limits during construction, before metadata inflation. Other codecs receive
/// their limits immediately afterward, before full decoding.
fn header_decoder<'a>(
    bytes: &'a [u8],
    format: ImageFormat,
    limits: Limits,
) -> Result<Box<dyn ImageDecoder + 'a>> {
    let reader = Cursor::new(bytes);
    let mut decoder: Box<dyn ImageDecoder> = match format {
        ImageFormat::Png => {
            let decoder = PngDecoder::with_limits(reader, limits.clone()).map_err(codec_error)?;
            if decoder.is_apng().map_err(codec_error)? {
                return Err(animated());
            }
            Box::new(decoder)
        }
        ImageFormat::Jpeg => Box::new(JpegDecoder::new(reader).map_err(codec_error)?),
        ImageFormat::WebP => {
            let decoder = WebPDecoder::new(reader).map_err(codec_error)?;
            if decoder.has_animation() {
                return Err(animated());
            }
            Box::new(decoder)
        }
        _ => unreachable!("format was checked"),
    };
    decoder.set_limits(limits).map_err(codec_error)?;
    Ok(decoder)
}

struct BoundedOutput {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl BoundedOutput {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            exceeded: false,
        }
    }

    fn finish(self, result: image::ImageResult<()>) -> Result<Option<Vec<u8>>> {
        if self.exceeded {
            return Ok(None);
        }
        result.map_err(codec_error)?;
        Ok(Some(self.bytes))
    }
}

impl Write for BoundedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(io::Error::other("encoded image exceeded output limit"));
        }
        let required = self.bytes.len() + bytes.len();
        if required > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(1024)
                .max(required)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(io::Error::other)?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_png(image: &DynamicImage, limit: usize) -> Result<Option<Vec<u8>>> {
    let mut output = BoundedOutput::new(limit);
    let result = PngEncoder::new(&mut output).write_image(
        image.as_bytes(),
        image.width(),
        image.height(),
        image.color().into(),
    );
    output.finish(result)
}

fn encode_jpeg(image: &DynamicImage, limit: usize) -> Result<Option<Vec<u8>>> {
    let mut output = BoundedOutput::new(limit);
    let rgb = image.to_rgb8();
    let result = JpegEncoder::new_with_quality(&mut output, 85).encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    );
    output.finish(result)
}

fn source_media_type(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::WebP => "image/webp",
        _ => unreachable!(),
    }
}
fn source_limit(limit: u64) -> ExecutionError {
    invalid(&format!("image source exceeds {limit} bytes; use a smaller image or increase max_source_bytes in ImageReadLimits"))
}
fn animated() -> ExecutionError {
    invalid("animated PNG/WebP is not a single image; export the desired frame as PNG, JPEG or static WebP")
}
fn invalid(message: &str) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidInput, message).into()
}
fn codec_error(error: image::ImageError) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidData, format!("image decoding/encoding failed: {error}; verify the file or export a smaller PNG/JPEG/WebP")).into()
}
