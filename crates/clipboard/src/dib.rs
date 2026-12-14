use std::io::Cursor;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DibError {
    #[error("invalid or truncated DIB buffer")]
    InvalidBuffer,
    #[error("unsupported DIB bit depth ({0} bpp) or compression ({1})")]
    UnsupportedFormat(u16, u32),
    #[error("image dimensions invalid or too large ({0}x{1})")]
    InvalidDimensions(u32, u32),
    #[error("PNG encode error: {0}")]
    PngEncode(#[from] png::EncodingError),
    #[error("PNG decode error: {0}")]
    PngDecode(#[from] png::DecodingError),
}

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const MAX_IMAGE_DIM: u32 = 16384;

/// Converts a Windows `CF_DIB` / `CF_DIBV5` memory block into a compact lossless PNG image.
/// Supports 32bpp BGRA/BGRX and 24bpp BGR, both bottom-up and top-down, `BI_RGB` and `BI_BITFIELDS`,
/// and repairs all-zero alpha channels produced by GDI / Paint / Snipping Tool screenshots.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, DibError> {
    if dib.len() < 40 {
        return Err(DibError::InvalidBuffer);
    }

    let header_size = u32::from_le_bytes(dib[0..4].try_into().unwrap()) as usize;
    if header_size < 40 || dib.len() < header_size {
        return Err(DibError::InvalidBuffer);
    }

    let width_i = i32::from_le_bytes(dib[4..8].try_into().unwrap());
    let height_i = i32::from_le_bytes(dib[8..12].try_into().unwrap());
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(dib[16..20].try_into().unwrap());
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().unwrap()) as usize;

    if width_i <= 0 || height_i == 0 {
        return Err(DibError::InvalidDimensions(width_i.max(0) as u32, height_i.unsigned_abs()));
    }
    let width = width_i as u32;
    let height = height_i.unsigned_abs();
    let top_down = height_i < 0;

    if width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        return Err(DibError::InvalidDimensions(width, height));
    }

    if compression != BI_RGB && compression != BI_BITFIELDS {
        return Err(DibError::UnsupportedFormat(bit_count, compression));
    }
    if bit_count != 24 && bit_count != 32 {
        return Err(DibError::UnsupportedFormat(bit_count, compression));
    }

    // For BITMAPINFOHEADER (40 bytes) with BI_BITFIELDS, 3 extra DWORD color masks follow header.
    let extra_masks = if header_size == 40 && compression == BI_BITFIELDS {
        12
    } else {
        0
    };
    let palette_bytes = clr_used * 4;
    let pixel_offset = header_size + extra_masks + palette_bytes;
    if pixel_offset >= dib.len() {
        return Err(DibError::InvalidBuffer);
    }

    let bytes_per_pixel = (bit_count / 8) as usize;
    let row_stride = ((width as usize * bytes_per_pixel) + 3) & !3;
    let required_pixels = row_stride.checked_mul(height as usize).ok_or(DibError::InvalidBuffer)?;
    if dib.len() < pixel_offset + required_pixels {
        return Err(DibError::InvalidBuffer);
    }

    let pixels = &dib[pixel_offset..pixel_offset + required_pixels];
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut any_non_zero_alpha = false;

    for y in 0..height as usize {
        let src_row_idx = if top_down { y } else { (height as usize) - 1 - y };
        let src_row = &pixels[src_row_idx * row_stride..src_row_idx * row_stride + (width as usize) * bytes_per_pixel];
        let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];

        if bit_count == 32 {
            for x in 0..width as usize {
                let s = x * 4;
                let d = x * 4;
                let b = src_row[s];
                let g = src_row[s + 1];
                let r = src_row[s + 2];
                let a = src_row[s + 3];
                if a != 0 {
                    any_non_zero_alpha = true;
                }
                dst_row[d] = r;
                dst_row[d + 1] = g;
                dst_row[d + 2] = b;
                dst_row[d + 3] = a;
            }
        } else {
            any_non_zero_alpha = true;
            for x in 0..width as usize {
                let s = x * 3;
                let d = x * 4;
                dst_row[d] = src_row[s + 2];
                dst_row[d + 1] = src_row[s + 1];
                dst_row[d + 2] = src_row[s];
                dst_row[d + 3] = 255;
            }
        }
    }

    // GDI/Paint screenshots frequently leave every alpha byte as 0 in 32bpp DIBs: restore opaque alpha.
    if !any_non_zero_alpha {
        for chunk in rgba.chunks_exact_mut(4) {
            chunk[3] = 255;
        }
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&rgba)?;
    }
    Ok(out)
}

/// Converts a PNG image into a universally compatible bottom-up 32bpp `BI_RGB` Windows `CF_DIB`.
pub fn png_to_dib(png_bytes: &[u8]) -> Result<Vec<u8>, DibError> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info()?;
    let mut buf = vec![0u8; reader.output_buffer_size().ok_or(DibError::InvalidBuffer)?];
    let info = reader.next_frame(&mut buf)?;
    let width = info.width;
    let height = info.height;
    if width == 0 || height == 0 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        return Err(DibError::InvalidDimensions(width, height));
    }

    let src = &buf[..info.buffer_size()];
    let pixel_bytes = (width as usize) * (height as usize) * 4;
    let mut dib = Vec::with_capacity(40 + pixel_bytes);

    // BITMAPINFOHEADER (40 bytes)
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (positive = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&BI_RGB.to_le_bytes()); // biCompression
    dib.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let channels = match info.color_type {
        png::ColorType::Rgba => 4usize,
        png::ColorType::Rgb => 3usize,
        png::ColorType::GrayscaleAlpha => 2usize,
        png::ColorType::Grayscale => 1usize,
        _ => return Err(DibError::InvalidBuffer),
    };

    dib.resize(40 + pixel_bytes, 0);
    let dst_pixels = &mut dib[40..];

    for y in 0..height as usize {
        let dst_row_idx = (height as usize) - 1 - y;
        let src_row = &src[y * (width as usize) * channels..(y + 1) * (width as usize) * channels];
        let dst_row = &mut dst_pixels[dst_row_idx * (width as usize) * 4..(dst_row_idx + 1) * (width as usize) * 4];
        for x in 0..width as usize {
            let d = x * 4;
            let (r, g, b, a) = match channels {
                4 => (src_row[x * 4], src_row[x * 4 + 1], src_row[x * 4 + 2], src_row[x * 4 + 3]),
                3 => (src_row[x * 3], src_row[x * 3 + 1], src_row[x * 3 + 2], 255),
                2 => {
                    let v = src_row[x * 2];
                    (v, v, v, src_row[x * 2 + 1])
                }
                _ => {
                    let v = src_row[x];
                    (v, v, v, 255)
                }
            };
            dst_row[d] = b;
            dst_row[d + 1] = g;
            dst_row[d + 2] = r;
            dst_row[d + 3] = a;
        }
    }

    Ok(dib)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_png_roundtrip_repairs_zero_alpha() {
        // 2x2 32bpp bottom-up DIB with all alpha bytes = 0 (classic GDI screenshot).
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&16u32.to_le_bytes());
        dib.extend_from_slice(&[0u8; 16]);
        // Bottom row then top row (BGRA with A=0)
        dib.extend_from_slice(&[
            10, 20, 30, 0, 40, 50, 60, 0, // bottom
            70, 80, 90, 0, 100, 110, 120, 0, // top
        ]);

        let png_bytes = dib_to_png(&dib).expect("dib to png");
        assert!(png_bytes.starts_with(b"\x89PNG"));

        let restored = png_to_dib(&png_bytes).expect("png to dib");
        assert_eq!(restored.len(), 40 + 16);
        // Alpha restored to 255 and pixel colors preserved.
        assert_eq!(&restored[40..44], &[10, 20, 30, 255]);
        assert_eq!(&restored[48..52], &[70, 80, 90, 255]);
    }
}
