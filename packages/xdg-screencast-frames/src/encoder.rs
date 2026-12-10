use std::io::Cursor;

use libspa::param::video::VideoFormat;

use crate::error::FrameCaptureError;

/// Supported CPU-readable 32-bit raw pixel formats negotiated via PipeWire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgrx,
    Bgra,
    Rgbx,
    Rgba,
}

impl PixelFormat {
    /// Converts a PipeWire SPA `VideoFormat` to a supported `PixelFormat`.
    pub fn from_spa_video_format(format: VideoFormat) -> Option<Self> {
        match format {
            VideoFormat::BGRx => Some(Self::Bgrx),
            VideoFormat::BGRA => Some(Self::Bgra),
            VideoFormat::RGBx => Some(Self::Rgbx),
            VideoFormat::RGBA => Some(Self::Rgba),
            _ => None,
        }
    }
}

/// CPU-mapped raw video frame captured from a PipeWire stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub data: Vec<u8>,
}

/// Validates frame dimensions, row stride, and buffer capacity before conversion/encoding.
pub fn validate_raw_frame(frame: &RawFrame) -> Result<(), FrameCaptureError> {
    if frame.width == 0 || frame.height == 0 {
        return Err(FrameCaptureError::EncodingError(format!(
            "Invalid frame dimensions: {}x{}",
            frame.width, frame.height
        )));
    }

    let row_bytes = frame
        .width
        .checked_mul(4)
        .ok_or_else(|| FrameCaptureError::EncodingError("Frame width overflow".into()))?;

    if frame.stride < row_bytes {
        return Err(FrameCaptureError::EncodingError(format!(
            "Invalid row stride {} for {}px wide frame (minimum {})",
            frame.stride, frame.width, row_bytes
        )));
    }

    let required_bytes = (frame.height - 1)
        .checked_mul(frame.stride)
        .and_then(|offset| offset.checked_add(row_bytes))
        .ok_or_else(|| FrameCaptureError::EncodingError("Frame byte size overflow".into()))?
        as usize;

    if frame.data.len() < required_bytes {
        return Err(FrameCaptureError::EncodingError(format!(
            "Truncated frame buffer: got {} bytes, need at least {} bytes",
            frame.data.len(),
            required_bytes
        )));
    }

    Ok(())
}

/// Converts a validated `RawFrame` into tightly packed 8-bit RGBA pixels.
pub fn convert_to_rgba(frame: &RawFrame) -> Result<Vec<u8>, FrameCaptureError> {
    validate_raw_frame(frame)?;

    let width = frame.width as usize;
    let height = frame.height as usize;
    let stride = frame.stride as usize;
    let row_bytes = width * 4;
    let mut rgba = vec![0u8; row_bytes * height];

    for y in 0..height {
        let src_row = &frame.data[y * stride..y * stride + row_bytes];
        let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];

        match frame.format {
            PixelFormat::Bgrx => {
                for (src, dst) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    dst[0] = src[2];
                    dst[1] = src[1];
                    dst[2] = src[0];
                    dst[3] = 255;
                }
            }
            PixelFormat::Bgra => {
                for (src, dst) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    dst[0] = src[2];
                    dst[1] = src[1];
                    dst[2] = src[0];
                    dst[3] = src[3];
                }
            }
            PixelFormat::Rgbx => {
                for (src, dst) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    dst[0] = src[0];
                    dst[1] = src[1];
                    dst[2] = src[2];
                    dst[3] = 255;
                }
            }
            PixelFormat::Rgba => {
                dst_row.copy_from_slice(src_row);
            }
        }
    }

    Ok(rgba)
}

/// Encodes a `RawFrame` into an in-memory PNG byte buffer without touching disk.
pub fn encode_png(frame: &RawFrame) -> Result<Vec<u8>, FrameCaptureError> {
    let rgba = convert_to_rgba(frame)?;
    let mut out = Vec::with_capacity(rgba.len() / 2);

    {
        let cursor = Cursor::new(&mut out);
        let mut encoder = png::Encoder::new(cursor, frame.width, frame.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);

        let mut writer = encoder
            .write_header()
            .map_err(|e| FrameCaptureError::EncodingError(format!("PNG header error: {e}")))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| FrameCaptureError::EncodingError(format!("PNG write error: {e}")))?;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_all_formats_with_stride_padding() {
        // 2x2 image with stride = 12 (4 bytes padding per row)
        let bgrx = RawFrame {
            width: 2,
            height: 2,
            stride: 12,
            format: PixelFormat::Bgrx,
            data: vec![
                30, 20, 10, 0, 60, 50, 40, 0, 99, 99, 99, 99, // row 0 + padding
                90, 80, 70, 0, 33, 22, 11, 0, 88, 88, 88, 88, // row 1 + padding
            ],
        };
        assert_eq!(
            convert_to_rgba(&bgrx).unwrap(),
            vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 11, 22, 33, 255]
        );

        let bgra = RawFrame {
            width: 2,
            height: 2,
            stride: 12,
            format: PixelFormat::Bgra,
            data: vec![
                30, 20, 10, 128, 60, 50, 40, 200, 0, 0, 0, 0, // row 0
                90, 80, 70, 64, 33, 22, 11, 255, 0, 0, 0, 0, // row 1
            ],
        };
        assert_eq!(
            convert_to_rgba(&bgra).unwrap(),
            vec![10, 20, 30, 128, 40, 50, 60, 200, 70, 80, 90, 64, 11, 22, 33, 255]
        );

        let rgbx = RawFrame {
            width: 2,
            height: 2,
            stride: 12,
            format: PixelFormat::Rgbx,
            data: vec![
                10, 20, 30, 0, 40, 50, 60, 0, 0, 0, 0, 0, // row 0
                70, 80, 90, 0, 11, 22, 33, 0, 0, 0, 0, 0, // row 1
            ],
        };
        assert_eq!(
            convert_to_rgba(&rgbx).unwrap(),
            vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 11, 22, 33, 255]
        );

        let rgba = RawFrame {
            width: 2,
            height: 2,
            stride: 12,
            format: PixelFormat::Rgba,
            data: vec![
                10, 20, 30, 128, 40, 50, 60, 200, 0, 0, 0, 0, // row 0
                70, 80, 90, 64, 11, 22, 33, 255, 0, 0, 0, 0, // row 1
            ],
        };
        assert_eq!(
            convert_to_rgba(&rgba).unwrap(),
            vec![10, 20, 30, 128, 40, 50, 60, 200, 70, 80, 90, 64, 11, 22, 33, 255]
        );
    }

    #[test]
    fn encodes_and_decodes_png_roundtrip_in_memory() {
        let frame = RawFrame {
            width: 3,
            height: 2,
            stride: 16, // 12 bytes pixel data + 4 bytes padding
            format: PixelFormat::Bgrx,
            data: vec![
                0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, // R, G, B
                255, 255, 255, 0, 0, 0, 0, 0, 10, 20, 30, 0, 0, 0, 0, 0, // White, Black, (30,20,10)
            ],
        };

        let png_bytes = encode_png(&frame).unwrap();
        assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");

        let decoder = png::Decoder::new(Cursor::new(&png_bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut decoded).unwrap();

        assert_eq!(info.width, 3);
        assert_eq!(info.height, 2);
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(
            &decoded[..info.buffer_size()],
            &[
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, // row 0
                255, 255, 255, 255, 0, 0, 0, 255, 30, 20, 10, 255, // row 1
            ]
        );
    }

    #[test]
    fn rejects_invalid_frames() {
        let zero_dim = RawFrame {
            width: 0,
            height: 10,
            stride: 40,
            format: PixelFormat::Rgba,
            data: vec![],
        };
        assert!(matches!(
            validate_raw_frame(&zero_dim),
            Err(FrameCaptureError::EncodingError(_))
        ));

        let bad_stride = RawFrame {
            width: 4,
            height: 2,
            stride: 12,
            format: PixelFormat::Rgba,
            data: vec![0; 64],
        };
        assert!(matches!(
            validate_raw_frame(&bad_stride),
            Err(FrameCaptureError::EncodingError(_))
        ));

        let truncated = RawFrame {
            width: 2,
            height: 2,
            stride: 8,
            format: PixelFormat::Rgba,
            data: vec![0; 15],
        };
        assert!(matches!(
            validate_raw_frame(&truncated),
            Err(FrameCaptureError::EncodingError(_))
        ));
    }
}

